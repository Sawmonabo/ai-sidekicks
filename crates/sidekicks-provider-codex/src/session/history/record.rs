//! Codex's newest turns back to the first shared one. Their items use the live row readers.

use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::event::declared_variants::AgentOutputPayload;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_policy::read_only_command::is_read_only_command;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::record_reading::{
    ProviderStep, ReadRecordParams, RecordAnchor, RecordComparison, RecordReading, StepEffect,
    recorded_row,
};
use sidekicks_provider::record_readers::{read_count, read_non_empty_string, read_present_member};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventDraftError};

use super::{
    CODEX_ITEM_IN_PROGRESS_STATUS, CODEX_TURNS_PAGE_LIMIT, CodexItemAnchor, CodexItemsCursor,
    ItemReading, ListedItemEntry, read_items_page, read_turns_page,
};
use crate::app_server_protocol::{
    AGENT_MESSAGE_ITEM_TYPE, COMMAND_EXECUTION_ITEM_TYPE, DYNAMIC_TOOL_CALL_ITEM_TYPE,
    IMAGE_GENERATION_ITEM_TYPE, IMAGE_VIEW_ITEM_TYPE, ITEM_COMPLETED_METHOD, ITEM_STARTED_METHOD,
    MCP_TOOL_CALL_ITEM_TYPE, PLAN_ITEM_TYPE, REASONING_ITEM_TYPE, THREAD_ITEMS_LIST_METHOD,
    THREAD_TURNS_LIST_METHOD, TurnItemsView, USER_MESSAGE_ITEM_TYPE, WEB_SEARCH_ITEM_TYPE,
};
use crate::delivery::rows::{
    CODEX_FAILED_ITEM_STATUSES, CodexItemRow, CodexRow, CodexRowRun, compose_codex_prose_piece,
    item_type, read_codex_item_completed_row, read_codex_item_prose, read_codex_tool_start_row,
    read_duration_ms, read_tool_failure_status,
};
use crate::transport::connection::{CodexAppServerConnection, CodexPageCursors};

/// The part of a recorded turn that can need more pages before import or verification.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RecordedItems {
    /// The provider turn's stable identifier.
    pub(super) id: String,
    items_view: Option<TurnItemsView>,
    /// The turn's recorded items, in provider order.
    pub(super) items: Vec<Map<String, Value>>,
}

/// Reads the history of a lead or helper, stopping once the newest shared turn has been read.
/// Fails when a page or a transcript row cannot be read.
pub(crate) async fn read_codex_record_after(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    params: ReadRecordParams,
    shell_lines: &ShellLineReadingBound,
    shells: &Arc<[PathBuf]>,
) -> Result<RecordReading, DriverError> {
    let run = CodexRowRun {
        session_id: params.session_id,
        run_id: params.run_id,
        agent_id: params.agent_id,
        binding_id: params.binding_id,
    };
    let mut turns = Vec::new();
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    let mut comparison = RecordComparison::new(&params.anchors);
    'pages: loop {
        let Some(page) = read_turns_page(
            connection,
            thread_id,
            cursor,
            CODEX_TURNS_PAGE_LIMIT,
            TurnItemsView::Full,
        )
        .await?
        else {
            break;
        };
        for raw in page.data {
            let mut turn: RecordedItems = serde_json::from_str(raw.get()).map_err(internal)?;
            turn.load_items(connection, thread_id, Some(&comparison))
                .await?;
            let shared = turn.items.iter().any(|item| shared_item(item, &comparison));
            turns.push(turn);
            if shared {
                break 'pages;
            }
        }
        cursor = cursors.next(THREAD_TURNS_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            break;
        }
    }
    for turn in turns.into_iter().rev() {
        let mut opened = false;
        for item in turn.items {
            if item_type(&item) == Some(USER_MESSAGE_ITEM_TYPE) {
                if let Some(client_id) = item.get("clientId").and_then(Value::as_str) {
                    opened |= comparison.opening(client_id).is_some();
                }
                continue;
            }
            let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
            let effect = if id.is_empty() || item_type(&item).is_none() {
                StepEffect::Unreadable
            } else if !opened {
                StepEffect::Changes
            } else {
                step_effect(&item, shell_lines, shells).await?
            };
            let rows = recorded_codex_item(&item, &run, shells)?;
            comparison.step(ProviderStep {
                provider_id: id.to_owned(),
                effect,
                is_opened_by_daemon_message: opened,
                rows,
            });
        }
    }
    Ok(comparison.finish())
}

fn shared_item(item: &Map<String, Value>, comparison: &RecordComparison<'_>) -> bool {
    let anchor = if item_type(item) == Some(USER_MESSAGE_ITEM_TYPE) {
        item.get("clientId")
            .and_then(Value::as_str)
            .and_then(|id| sidekicks_contracts::run::queue::QueueItemId::new(id).ok())
            .map(RecordAnchor::TurnOpening)
    } else {
        item.get("id")
            .and_then(Value::as_str)
            .map(|id| RecordAnchor::Step(id.to_owned()))
    };
    anchor.is_some_and(|anchor| comparison.contains(&anchor))
}

impl RecordedItems {
    /// Completes a partial turn, reading only the suffix after an agreed item when possible.
    /// Fails when the provider cannot supply a page.
    pub(super) async fn load_items(
        &mut self,
        connection: &CodexAppServerConnection,
        thread_id: &str,
        comparison: Option<&RecordComparison<'_>>,
    ) -> Result<(), DriverError> {
        if matches!(self.items_view, Some(TurnItemsView::Full) | None) {
            return Ok(());
        }
        let agreed = comparison.and_then(|comparison| {
            self.items
                .iter()
                .enumerate()
                .rev()
                .find_map(|(index, item)| {
                    let id = item.get("id")?.as_str()?;
                    shared_item(item, comparison).then(|| (index + 1, id.to_owned()))
                })
        });
        self.items
            .truncate(agreed.as_ref().map_or(0, |(count, _)| *count));
        let mut cursor =
            agreed.map(|(_, item_id)| CodexItemsCursor::Anchor(CodexItemAnchor::Item { item_id }));
        let mut cursors = CodexPageCursors::default();
        loop {
            let page =
                read_items_page(connection, thread_id, &self.id, cursor, ItemReading::Full).await?;
            for raw in page.data {
                let entry: ListedItemEntry = serde_json::from_str(raw.get()).map_err(internal)?;
                let item = match entry.item {
                    Some(item) => serde_json::from_str(item.get()).map_err(internal)?,
                    None => Map::new(),
                };
                self.items.push(item);
            }
            cursor = cursors
                .next(THREAD_ITEMS_LIST_METHOD, page.next_cursor)?
                .map(CodexItemsCursor::Page);
            if cursor.is_none() {
                break;
            }
        }
        Ok(())
    }
}

/// Maps a stored item using the same readers as the live frame stream.
pub(crate) fn recorded_codex_item(
    item: &Map<String, Value>,
    run: &CodexRowRun,
    shells: &Arc<[PathBuf]>,
) -> Result<Vec<SessionEventDraft>, DriverError> {
    let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
    let mut rows = Vec::new();
    if let Some(prose) = read_codex_item_prose(item) {
        if let Some(piece) =
            compose_codex_prose_piece(run, id, prose.row_type, prose.text, ITEM_COMPLETED_METHOD)
        {
            rows.push(draft(piece).map_err(internal)?);
        }
    } else if let Some(start) = read_codex_tool_start_row(item, run, shells, ITEM_STARTED_METHOD) {
        let opening = start.event.opening_action();
        rows.push(draft(start).map_err(internal)?);
        if recorded_tool_completed(item)
            && let Some(end) = read_codex_item_completed_row(
                item,
                run,
                ITEM_COMPLETED_METHOD,
                read_duration_ms(item, None, None),
                opening,
                shells,
            )
        {
            rows.push(draft(end).map_err(internal)?);
        }
    }
    Ok(rows)
}

// A recorded item can still be the opening. A statusless sleep in particular has the same
// requested delay at both ends, so only its completion timestamp can close it.
fn recorded_tool_completed(item: &Map<String, Value>) -> bool {
    let status = read_non_empty_string(item, "status");
    if matches!(status, Some(CODEX_ITEM_IN_PROGRESS_STATUS | "in_progress")) {
        return false;
    }
    if status == Some("completed")
        || read_tool_failure_status(item).is_some()
        || read_count(item, "completedAtMs").is_some_and(|time| time != 0)
    {
        return true;
    }
    // Older turns can have results without lifecycle times. An image generation starts
    // with an empty inline result.
    let present = |key| read_present_member(item, key).is_some();
    let named = |key| read_non_empty_string(item, key).is_some();
    match item_type(item) {
        // An in-flight search can already have an action. In untimed history only the
        // end supplies one, even when its query is empty.
        Some(WEB_SEARCH_ITEM_TYPE) => {
            present("results") || (!present("startedAtMs") && (present("action") || named("query")))
        }
        Some(IMAGE_GENERATION_ITEM_TYPE) => {
            present("failure") || named("savedPath") || named("fileId") || named("result")
        }
        Some(IMAGE_VIEW_ITEM_TYPE) => !present("startedAtMs") && named("path"),
        Some(COMMAND_EXECUTION_ITEM_TYPE) => present("exitCode"),
        Some(MCP_TOOL_CALL_ITEM_TYPE) => present("result") || present("error"),
        Some(DYNAMIC_TOOL_CALL_ITEM_TYPE) => present("success"),
        _ => false,
    }
}

fn draft(row: CodexItemRow) -> Result<SessionEventDraft, SessionEventDraftError> {
    let body = row.event.body;
    match row.event.row {
        CodexRow::Late(row) => recorded_row(row, body),
        CodexRow::Thinking(payload) => {
            let session_id = payload.session_id;
            let event = SessionEvent::AgentThinkingUpdated(AgentOutputPayload::Run(payload));
            Ok(SessionEventDraft::of_session(session_id, &event)?
                .with_content_body(body.unwrap_or_default()))
        }
    }
}

async fn step_effect(
    item: &Map<String, Value>,
    shell_lines: &ShellLineReadingBound,
    shells: &Arc<[PathBuf]>,
) -> Result<StepEffect, DriverError> {
    Ok(match item_type(item) {
        Some(
            AGENT_MESSAGE_ITEM_TYPE
            | REASONING_ITEM_TYPE
            | PLAN_ITEM_TYPE
            | WEB_SEARCH_ITEM_TYPE
            | IMAGE_VIEW_ITEM_TYPE,
        ) => StepEffect::ReadOnly,
        Some(COMMAND_EXECUTION_ITEM_TYPE) => {
            // An in-progress item only has an invocation. Even if the executor has
            // already closed its window, the provider has yet to record the result.
            let status = item.get("status").and_then(Value::as_str);
            if !status.is_some_and(|status| {
                status == "completed" || CODEX_FAILED_ITEM_STATUSES.contains(&status)
            }) {
                return Ok(StepEffect::Unreadable);
            }
            let Some(line) = item.get("command").and_then(Value::as_str) else {
                return Ok(StepEffect::Unreadable);
            };
            let line = line.to_owned();
            let shells = Arc::clone(shells);
            shell_lines
                .read(line.len(), move |reader| {
                    if is_read_only_command(reader, &line, shells.as_ref()) {
                        // The relay captures the command inside a provider shell invocation.
                        let command = sidekicks_policy::shell_commands::unwrap_shell_command_line(
                            &line,
                            shells.as_ref(),
                        );
                        StepEffect::ReadOnlyCommand(command.into())
                    } else {
                        StepEffect::Changes
                    }
                })
                .await
                .map_err(internal)?
        }
        _ => StepEffect::Changes,
    })
}

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> DriverError {
    DriverError::Internal(Box::new(error))
}
