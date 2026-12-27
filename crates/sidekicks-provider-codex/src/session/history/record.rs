//! Codex's active turns in delivery order. Their items use the live row readers.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::event::declared_variants::AgentOutputPayload;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_policy::read_only_command::is_read_only_command;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::record_reading::{
    ProviderStep, ReadRecordParams, RecordComparison, RecordReading, StepEffect, recorded_row,
};
use sidekicks_provider::record_readers::{read_count, read_non_empty_string, read_present_member};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventDraftError};

use super::{
    CODEX_ITEM_IN_PROGRESS_STATUS, CODEX_TURNS_PAGE_LIMIT, CodexPage, ItemReading, ListedTurnId,
    SortDirection, read_items_page, read_turns_page,
};
use crate::app_server_protocol::{
    AGENT_MESSAGE_ITEM_TYPE, COMMAND_EXECUTION_ITEM_TYPE, CONTEXT_COMPACTION_ITEM_TYPE,
    DYNAMIC_TOOL_CALL_ITEM_TYPE, ENTERED_REVIEW_MODE_ITEM_TYPE, FUNCTION_CALL_OUTPUT_ITEM_TYPE,
    HOOK_PROMPT_ITEM_TYPE, IMAGE_GENERATION_ITEM_TYPE, IMAGE_VIEW_ITEM_TYPE, ITEM_COMPLETED_METHOD,
    ITEM_STARTED_METHOD, MCP_TOOL_CALL_ITEM_TYPE, PLAN_ITEM_TYPE, REASONING_ITEM_TYPE,
    SUB_AGENT_ACTIVITY_ITEM_TYPE, THREAD_ITEMS_LIST_METHOD, THREAD_TURNS_LIST_METHOD,
    TurnItemsView, USER_MESSAGE_ITEM_TYPE, WEB_SEARCH_ITEM_TYPE,
};
use crate::delivery::rows::{
    CODEX_FAILED_ITEM_STATUSES, CodexItemRow, CodexRow, CodexRowRun, compose_codex_prose_piece,
    item_type, read_codex_item_completed_row, read_codex_item_prose, read_codex_tool_start_row,
    read_duration_ms, read_tool_failure_status,
};
use crate::transport::connection::{CodexAppServerConnection, CodexPageCursors};

// A history read needs the output and both timestamps. Header-only lookups
// elsewhere can accept deferred outputs but these rows will be imported.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedItem {
    turn_id: String,
    item: Map<String, Value>,
    #[serde(default)]
    output_deferred: bool,
    started_at_ms: Option<i64>,
    completed_at_ms: Option<i64>,
}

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

/// Compares a lead or helper one page at a time, keeping only the unmatched steps.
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
    let mut comparison = RecordComparison::new(&params.anchors);
    let mut steps = Vec::new();
    visit_turns(connection, thread_id, async |turn: RecordedItems| {
        // A helper may have no queued opener. Only its first unmatched item can
        // authorize removing this turn, and never after a shared item in it.
        let mut cut_before_turn = ProviderTurnId::new(turn.id).ok();
        let mut opened = false;
        for item in turn.items {
            let kind = item_type(&item)
                .filter(|name| !name.is_empty())
                .ok_or_else(incomplete)?;
            let id = read_non_empty_string(&item, "id").ok_or_else(incomplete)?;
            // These frames belong to their own lifecycle handlers. They
            // produce no transcript step and cannot establish agreement.
            if matches!(
                kind,
                CONTEXT_COMPACTION_ITEM_TYPE
                    | ENTERED_REVIEW_MODE_ITEM_TYPE
                    | HOOK_PROMPT_ITEM_TYPE
                    | SUB_AGENT_ACTIVITY_ITEM_TYPE
            ) {
                continue;
            }
            if kind == FUNCTION_CALL_OUTPUT_ITEM_TYPE {
                // Codex can open a background turn with a terminal tool
                // result instead of one of the daemon's prompts.
                opened = false;
                continue;
            }
            if kind == USER_MESSAGE_ITEM_TYPE {
                let prompt = read_non_empty_string(&item, "clientId").unwrap_or_default();
                opened = comparison.opening(prompt).is_some();
                if opened {
                    cut_before_turn = None;
                    steps.clear();
                }
                continue;
            }
            // Live reasoning deltas do not prove that the reply was delivered.
            // Only those fragments can be dropped by a later exact match.
            let rows: Vec<_> = recorded_codex_item(&item, &run, shells)?
                .into_iter()
                .map(|(row, at)| match at {
                    Some(at) => row.with_occurred_at(at),
                    None => row,
                })
                .collect();
            if comparison.step(id, rows.first().map(SessionEventDraft::event_type)) {
                cut_before_turn = None;
                steps.clear();
                continue;
            }
            let effect = if rows.is_empty() {
                StepEffect::Unreadable
            } else if !opened {
                StepEffect::Changes
            } else {
                step_effect(&item, shell_lines, shells).await?
            };
            steps.push(ProviderStep {
                cut_before_turn: cut_before_turn.take(),
                provider_id: id.to_owned(),
                effect,
                is_opened_by_daemon_message: opened,
                rows,
            });
        }

        Ok(())
    })
    .await?;
    Ok(comparison.finish(steps))
}

/// Read the complete native history for a helper cut. Bind the payload of every
/// item, including prompts and outputs without a corresponding transcript row.
/// Item pages can supply optional lifecycle times separately from the payload.
pub(crate) async fn helper_history(
    connection: &CodexAppServerConnection,
    thread_id: &str,
) -> Result<Vec<(String, Sha256Hex)>, DriverError> {
    let mut history = Vec::new();
    visit_turns(connection, thread_id, async |mut turn: RecordedItems| {
        for item in &mut turn.items {
            item.remove("startedAtMs");
            item.remove("completedAtMs");
        }
        let items = serde_json::to_value(turn.items).map_err(internal)?;
        history.push((turn.id, digest_canonical_json(&items).map_err(internal)?));
        Ok(())
    })
    .await?;
    Ok(history)
}

async fn visit_turns(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    mut visit: impl AsyncFnMut(RecordedItems) -> Result<(), DriverError>,
) -> Result<(), DriverError> {
    let mut turns = HashSet::new();
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    let mut head = None;
    loop {
        let page = read_turns_page(
            connection,
            thread_id,
            cursor,
            CODEX_TURNS_PAGE_LIMIT,
            TurnItemsView::Full,
            Some(SortDirection::Asc),
        )
        .await?
        .ok_or_else(incomplete)?;
        check_page(&page, turns.is_empty())?;
        cursor = cursors.next(THREAD_TURNS_LIST_METHOD, page.next_cursor)?;
        let mut last = None;
        for raw in page.data {
            let mut turn: RecordedItems = serde_json::from_str(raw.get()).map_err(internal)?;
            if turn.id.trim().is_empty() || !turns.insert(turn.id.clone()) {
                return Err(incomplete());
            }
            // A single full reply needs no other read. Full pages lack a revision,
            // so bracket continuations with the newest header and its native revision.
            if head.is_none() && (cursor.is_some() || turn.partial()) {
                head = Some(record_head(connection, thread_id).await?);
            }
            turn.load_items(connection, thread_id).await?;
            last = Some(turn.id.clone());
            visit(turn).await?;
        }
        if cursor.is_none() {
            if let Some(before) = head
                && (last.as_ref() != Some(&before.0)
                    || record_head(connection, thread_id).await? != before)
            {
                return Err(incomplete());
            }
            return Ok(());
        }
    }
}

fn incomplete() -> DriverError {
    internal(std::io::Error::from(std::io::ErrorKind::InvalidData))
}

fn check_page(page: &CodexPage, allow_empty: bool) -> Result<(), DriverError> {
    if !page.has_cursor
        || page.next_cursor.as_deref() == Some("")
        || (page.data.is_empty() && (!allow_empty || page.next_cursor.is_some()))
    {
        return Err(incomplete());
    }
    Ok(())
}

async fn record_head(
    connection: &CodexAppServerConnection,
    thread: &str,
) -> Result<(String, Option<String>), DriverError> {
    let page = read_turns_page(connection, thread, None, 1, TurnItemsView::NotLoaded, None)
        .await?
        .ok_or_else(incomplete)?;
    check_page(&page, false)?;
    let [raw] = page.data.as_slice() else {
        return Err(incomplete());
    };
    let turn: ListedTurnId = serde_json::from_str(raw.get()).map_err(internal)?;
    let id = turn
        .id
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(incomplete)?;
    if page.items_revision.as_deref() == Some("") {
        return Err(incomplete());
    }
    Ok((id, page.items_revision))
}

impl RecordedItems {
    fn partial(&self) -> bool {
        !matches!(self.items_view, Some(TurnItemsView::Full) | None)
    }

    /// Replaces a partial summary with the turn's own pages from the start.
    /// Fails when any item cannot be attributed to the selected turn.
    pub(super) async fn load_items(
        &mut self,
        connection: &CodexAppServerConnection,
        thread_id: &str,
    ) -> Result<(), DriverError> {
        if !self.partial() {
            return Ok(());
        }
        self.items.clear();
        let mut cursor = None;
        let mut cursors = CodexPageCursors::default();
        loop {
            let page =
                read_items_page(connection, thread_id, &self.id, cursor, ItemReading::Full).await?;
            check_page(&page, false)?;
            for raw in page.data {
                let entry: RecordedItem = serde_json::from_str(raw.get()).map_err(internal)?;
                if entry.output_deferred || entry.turn_id != self.id {
                    return Err(incomplete());
                }
                let mut item = entry.item;
                for (field, value) in [
                    ("startedAtMs", entry.started_at_ms),
                    ("completedAtMs", entry.completed_at_ms),
                ] {
                    if let Some(time) = value
                        && read_present_member(&item, field).is_none()
                    {
                        item.insert(field.to_owned(), Value::from(time));
                    }
                }
                self.items.push(item);
            }
            cursor = cursors.next(THREAD_ITEMS_LIST_METHOD, page.next_cursor)?;
            if cursor.is_none() {
                return Ok(());
            }
        }
    }
}

/// Maps a stored item using the same readers as the live frame stream.
pub(super) fn recorded_codex_item(
    item: &Map<String, Value>,
    run: &CodexRowRun,
    shells: &Arc<[PathBuf]>,
) -> Result<Vec<(SessionEventDraft, Option<WireInstant>)>, DriverError> {
    let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
    let mut rows = Vec::new();
    let dated = |row, key: &str| -> Result<_, DriverError> {
        let draft = draft(row).map_err(internal)?;
        let at = item
            .get(key)
            .and_then(Value::as_i64)
            .and_then(|time| jiff::Timestamp::from_millisecond(time).ok())
            .and_then(WireInstant::from_timestamp);
        Ok((draft, at))
    };
    if let Some(prose) = read_codex_item_prose(item) {
        if let Some(piece) =
            compose_codex_prose_piece(run, id, prose.row_type, prose.text, ITEM_COMPLETED_METHOD)
        {
            rows.push(dated(piece, "startedAtMs")?);
        }
    } else if let Some(start) = read_codex_tool_start_row(item, run, shells, ITEM_STARTED_METHOD) {
        let opening = start.event.opening_action();
        rows.push(dated(start, "startedAtMs")?);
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
            rows.push(dated(end, "completedAtMs")?);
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
