//! The commands a conversation left running, and ending them. An interrupt stops the turn but not
//! its commands, and a command outlives its turn until it exits, so the daemon ends them itself on
//! an interrupt and at a session's close, and reads them before it lets go of a conversation.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;

use crate::app_server_protocol::{
    COMMAND_EXECUTION_ITEM_TYPE, THREAD_BACKGROUND_TERMINALS_CLEAN_METHOD,
    THREAD_BACKGROUND_TERMINALS_LIST_METHOD, THREAD_BACKGROUND_TERMINALS_TERMINATE_METHOD,
    ThreadBackgroundTerminalsCleanParams, ThreadBackgroundTerminalsListParams,
    ThreadBackgroundTerminalsTerminateParams,
};
use crate::session::detached_conversation::CODEX_DETACHED_INTERRUPT_DEADLINE;
use crate::session::errors::CodexError;
use crate::session::history::{ItemReading, find_turn_item};
use crate::transport::connection::{CodexAppServerConnection, CodexPageCursors, read_codex_object};
use crate::transport::diagnostics::CodexTeardownStep;

/// The most pages one list read follows, so a cursor that never ends cannot spin the read.
const BACKGROUND_TERMINALS_PAGE_LIMIT: usize = 20;

// The members of a list page the read reads; an absent or empty `nextCursor` ends the paging.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TerminalsPage {
    data: Vec<RunningCommand>,
    next_cursor: Option<String>,
}

/// The terminal that still runs, and its owning item when the provider identifies it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RunningCommand {
    process_id: String,
    item_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommandItem {
    #[serde(rename = "type")]
    kind: String,
    id: String,
    process_id: Option<String>,
}

// The member of a terminate's reply the stop reads.
#[derive(Deserialize)]
struct TerminateReply {
    terminated: bool,
}

/// Every running process with its owning item when known. A malformed page,
/// ambiguous process or unfinished list must keep the conversation open.
/// Fails on a request error, a repeated cursor or a reply outside those bounds.
pub(crate) async fn list_codex_running_commands(
    connection: &CodexAppServerConnection,
    thread_id: &str,
) -> Result<Vec<RunningCommand>, CodexError> {
    let mut commands = Vec::new();
    let mut processes = HashSet::new();
    let mut items = HashSet::new();
    let mut cursor: Option<String> = None;
    let mut cursors = CodexPageCursors::default();
    for _page in 0..BACKGROUND_TERMINALS_PAGE_LIMIT {
        let reply = connection
            .request(
                THREAD_BACKGROUND_TERMINALS_LIST_METHOD,
                &ThreadBackgroundTerminalsListParams {
                    cursor: cursor.clone(),
                    limit: None,
                    thread_id: thread_id.to_owned(),
                },
            )
            .await?;
        let page = read_codex_object::<TerminalsPage>(reply.get()).ok_or_else(|| {
            CodexError::Transport {
                detail: format!(
                    "The Codex service's \"{THREAD_BACKGROUND_TERMINALS_LIST_METHOD}\" reply is \
                     not a page."
                ),
                cause: None,
            }
        })?;
        for command in page.data {
            if command.process_id.trim().is_empty()
                || !processes.insert(command.process_id.clone())
                || command
                    .item_id
                    .as_ref()
                    .is_some_and(|id| id.trim().is_empty() || !items.insert(id.clone()))
            {
                return Err(CodexError::Transport {
                    detail: "Codex did not identify a running process uniquely.".to_owned(),
                    cause: None,
                });
            }
            commands.push(command);
        }
        cursor = cursors.next(THREAD_BACKGROUND_TERMINALS_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            return Ok(commands);
        }
    }
    Err(CodexError::Transport {
        detail: format!(
            "The Codex service's \"{THREAD_BACKGROUND_TERMINALS_LIST_METHOD}\" kept naming \
             another page past {BACKGROUND_TERMINALS_PAGE_LIMIT}."
        ),
        cause: None,
    })
}

/// Ends the commands of one turn. A terminal without a confirmed item in this
/// turn stays alone. The same item must still own the process at termination.
pub(crate) async fn end_codex_turn_commands(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    turn_id: &str,
) {
    let cleanup = end_matching_commands(connection, thread_id, turn_id);
    if let Err(error) = tokio::time::timeout(CODEX_DETACHED_INTERRUPT_DEADLINE, cleanup).await {
        CodexTeardownStep::BackgroundTerminalTerminate.report_failed(error);
    }
}

async fn end_matching_commands(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    turn_id: &str,
) {
    let commands = match list_codex_running_commands(connection, thread_id).await {
        Ok(commands) => commands,
        Err(error) => return CodexTeardownStep::BackgroundTerminalList.report_failed(error),
    };
    let mut candidates: HashMap<&str, &str> = commands
        .iter()
        .filter_map(|command| Some((command.item_id.as_deref()?, command.process_id.as_str())))
        .collect();
    if candidates.is_empty() || turn_id.trim().is_empty() {
        return;
    }
    let mut matched = Vec::new();
    let reading = ItemReading::Commands {
        max_pages: BACKGROUND_TERMINALS_PAGE_LIMIT,
    };
    if let Err(error) = find_turn_item(connection, thread_id, turn_id, reading, |raw| {
        if let Some(item) = read_codex_object::<CommandItem>(raw.get())
            && item.kind == COMMAND_EXECUTION_ITEM_TYPE
            && let Some((id, process)) = candidates.remove_entry(item.id.as_str())
            && item
                .process_id
                .as_deref()
                .is_none_or(|listed| listed == process)
        {
            matched.push((id, process));
        }
        candidates.is_empty()
    })
    .await
    {
        return CodexTeardownStep::BackgroundTerminalList.report_failed(error);
    }
    for (id, process) in matched {
        if let Err(error) =
            terminate_codex_running_command(connection, thread_id, id, Some(process), || true).await
        {
            CodexTeardownStep::BackgroundTerminalTerminate.report_failed(error);
        }
    }
}

/// Rechecks the item on the original thread just before sending a process-only
/// terminate. A missing or reused process is never a target. Only the provider's
/// positive answer confirms termination. A late item completion can still end the row.
/// Fails as the list or terminate request fails.
pub(crate) async fn terminate_codex_running_command(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    item_id: &str,
    process_id: Option<&str>,
    still_owned: impl FnOnce() -> bool,
) -> Result<bool, CodexError> {
    let commands = list_codex_running_commands(connection, thread_id).await?;
    // The item sent before approval may not have named a process yet. The
    // list accepts only unique pairs, and every known process must agree.
    let Some(command) = commands.iter().find(|command| {
        command.item_id.as_deref() == Some(item_id)
            && process_id.is_none_or(|id| id == command.process_id)
    }) else {
        return Ok(false);
    };
    if !still_owned() {
        return Ok(false);
    }
    terminate_process(connection, thread_id, &command.process_id).await
}

async fn end_command(connection: &CodexAppServerConnection, thread_id: &str, process_id: &str) {
    if let Err(error) = terminate_process(connection, thread_id, process_id).await {
        CodexTeardownStep::BackgroundTerminalTerminate.report_failed(error);
    }
}

/// Closing the entire conversation ends every command and drops its records.
/// A failed step is reported while the remaining steps still run.
pub(crate) async fn close_codex_running_commands(
    connection: &CodexAppServerConnection,
    thread_id: &str,
) {
    let commands = match list_codex_running_commands(connection, thread_id).await {
        Ok(commands) => commands,
        Err(error) => {
            CodexTeardownStep::BackgroundTerminalList.report_failed(error);
            Vec::new()
        }
    };
    for command in commands {
        end_command(connection, thread_id, &command.process_id).await;
    }
    let cleaned = connection
        .request(
            THREAD_BACKGROUND_TERMINALS_CLEAN_METHOD,
            &ThreadBackgroundTerminalsCleanParams {
                thread_id: thread_id.to_owned(),
            },
        )
        .await;
    if let Err(error) = cleaned {
        CodexTeardownStep::BackgroundTerminalClean.report_failed(error);
    }
}

/// Asks the service to terminate `thread_id`'s background terminal `process_id`, answering Codex's
/// `terminated`. Fails as the request fails, and with `CodexError::Transport` for a reply that
/// names no `terminated`.
async fn terminate_process(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    process_id: &str,
) -> Result<bool, CodexError> {
    let reply = connection
        .request(
            THREAD_BACKGROUND_TERMINALS_TERMINATE_METHOD,
            &ThreadBackgroundTerminalsTerminateParams {
                process_id: process_id.to_owned(),
                thread_id: thread_id.to_owned(),
            },
        )
        .await?;
    let read =
        read_codex_object::<TerminateReply>(reply.get()).ok_or_else(|| CodexError::Transport {
            detail: format!(
                "The Codex service's \"{THREAD_BACKGROUND_TERMINALS_TERMINATE_METHOD}\" reply \
                 names no \"terminated\"."
            ),
            cause: None,
        })?;
    Ok(read.terminated)
}
