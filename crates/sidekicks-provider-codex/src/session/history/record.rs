//! Codex's active turns in delivery order. Their items use the live row readers.

pub(super) mod activity;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::queue::{MessageText, QueueItemId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_policy::read_only_command::is_read_only_command;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::RecordedPrompt;
use sidekicks_provider::driver::import::transfer::NativeStage;
use sidekicks_provider::driver::record_reading::{
    ProviderStep, ReadRecordParams, RecordAnchor, RecordComparison, RecordReading,
    RecordedBlockIdentity, StepEffect, recorded_row, recorded_thinking,
};
use sidekicks_provider::record_readers::{read_count, read_non_empty_string, read_present_member};
use sidekicks_store::events::session::appender::SessionEventDraft;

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
    is_codex_tool_item, item_key, item_type, read_codex_item_completed_row, read_codex_item_prose,
    read_codex_tool_start_row, read_duration_ms, read_tool_failure_status, recorded_server,
};
use crate::run::helper_move::is_codex_helper_move_note;
use crate::session::calls::call_codex_session;
use crate::session::inbound::{CodexSessionCall, CodexSessionInboundSender};
use crate::thread::view::request_thread_reading;
use crate::transport::connection::{
    CODEX_REQUEST_TIMEOUT, CodexAppServerConnection, CodexPageCursors,
};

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

/// A historical boundary receives a new item id. Use its ordinal within the native
/// turn instead. The carrying run scopes it to the original conversation.
pub(crate) fn compaction_occurrence(turn_id: &str, ordinal: usize) -> Sha256Hex {
    digest_canonical_json(&serde_json::json!([turn_id, ordinal]))
        .expect("a turn name and bounded ordinal are canonical")
}

/// Compares a lead or helper one page at a time, keeping only the unmatched steps.
/// Fails when a page or a transcript row cannot be read.
pub(crate) async fn read_codex_record_after(
    connection: &Arc<CodexAppServerConnection>,
    inbound: Option<&CodexSessionInboundSender>,
    thread_id: &str,
    conversation: SessionId,
    params: ReadRecordParams,
    shell_lines: &ShellLineReadingBound,
    shells: &Arc<[PathBuf]>,
) -> Result<RecordReading, DriverError> {
    // Codex serializes thread/read with thread/revert on this thread. Its
    // listings run concurrently. Never let Keep or a resumed Undo decide
    // from a listing that raced an earlier cut whose reply was lost.
    if let Some(helper) = &params.subagent_id
        && (helper.as_str() != thread_id
            || request_thread_reading(connection, thread_id, CODEX_REQUEST_TIMEOUT)
                .await?
                .is_none_or(|thread| thread.id.as_deref() != Some(thread_id)))
    {
        return Err(incomplete());
    }
    let params = &params;
    let comparison = RecordComparison::new(&params.anchors);
    let activity = activity::Activity::new(connection, thread_id, Some(&params.observed));
    let start = (comparison, Vec::new(), Vec::new(), activity);
    let reading = fold_turns(
        connection,
        thread_id,
        None,
        start,
        |state, turn| async move {
            let (mut comparison, mut steps, mut results, mut activity) = state;
            activity.begin_turn(&turn.id);
            let before_turn = comparison.through();
            // A child may compact before its first shared message. Only an exact
            // native item in this turn can name the owner of that leading activity.
            let leading_owner = params.anchors.get(before_turn).and_then(|anchor| {
                let expected = match &anchor.anchor {
                    RecordAnchor::Tool { id, .. } => id,
                    RecordAnchor::Step { id, kind, .. }
                        if *kind != SessionEventType::UserMessageSent =>
                    {
                        id
                    }
                    RecordAnchor::Step { .. } | RecordAnchor::TurnOpening(_) => return None,
                };
                turn.items
                    .iter()
                    .any(|item| {
                        read_non_empty_string(item, "id") == Some(expected.as_str())
                            && (is_codex_tool_item(item) || read_codex_item_prose(item).is_some())
                    })
                    .then_some(anchor.run_id)
            });
            // A helper may have no queued opener. Only its first unmatched item can
            // authorize removing this turn, and never after a shared item in it.
            let mut cut_before_turn = ProviderTurnId::new(turn.id).ok();
            let mut opened = false;
            for item in turn.items {
                let kind = item_type(&item)
                    .filter(|name| !name.is_empty())
                    .ok_or_else(incomplete)?;
                let id = read_non_empty_string(&item, "id").ok_or_else(incomplete)?;
                if matches!(kind, ENTERED_REVIEW_MODE_ITEM_TYPE | HOOK_PROMPT_ITEM_TYPE) {
                    continue;
                }
                if kind == FUNCTION_CALL_OUTPUT_ITEM_TYPE {
                    // Codex can open a background turn with a terminal tool
                    // result instead of one of the daemon's prompts.
                    opened = false;
                    continue;
                }
                let mut key = item_key(params.run_id, id, &item);
                if kind == USER_MESSAGE_ITEM_TYPE {
                    if is_helper_move_note(&item) {
                        continue;
                    }
                    let client = read_non_empty_string(&item, "clientId");
                    // A helper's native assignment and a delivered peer message
                    // belong to their own lifecycles. A client id alone proves neither.
                    if (params.subagent_id.is_some() && client.is_none())
                        || client.is_some_and(|id| params.received.contains(conversation, id))
                    {
                        opened = false;
                        continue;
                    }
                    opened = comparison.expected_opening().is_some()
                        && comparison.opening(client.unwrap_or_default()).is_some();
                    if opened {
                        cut_before_turn = None;
                        steps.clear();
                        continue;
                    }
                    let prompt = recorded_prompt(&item, None)?.ok_or_else(incomplete)?;
                    if comparison.imported_prompt(&prompt) {
                        cut_before_turn = None;
                        steps.clear();
                        continue;
                    }
                    steps.push(ProviderStep {
                        cut_before_turn: cut_before_turn.take(),
                        item: key,
                        effect: StepEffect::Changes,
                        boundary: comparison.boundary(false),
                        prompt: Some(prompt),
                        rows: Vec::new(),
                    });
                    continue;
                }
                let tool = is_codex_tool_item(&item);
                let shared = if tool {
                    comparison.tool(id, recorded_server(&item))
                } else {
                    None
                };
                // Concurrent child and compaction rows cannot establish or break an agreement.
                // Keep their native positions outside the comparison of executable steps.
                let current = if comparison.through() > before_turn {
                    Some(params.anchors[comparison.through() - 1].run_id)
                } else if comparison.diverged() || comparison.through() == params.anchors.len() {
                    Some(params.run_id)
                } else {
                    leading_owner
                };
                let mut owner = CodexRowRun {
                    session_id: params.session_id,
                    run_id: current.unwrap_or(key.run_id),
                    agent_id: params.agent_id,
                    binding_id: params.binding_id.clone(),
                };
                if current.is_some() {
                    for event in activity.read(&item, &owner).await? {
                        let step = ProviderStep {
                            cut_before_turn: None,
                            item: event.key,
                            prompt: None,
                            effect: StepEffect::ReadOnly,
                            boundary: comparison.boundary(opened),
                            rows: vec![event.row],
                        };
                        if comparison.diverged() {
                            steps.push(step);
                        } else {
                            results.push(step);
                        }
                    }
                }
                if matches!(
                    kind,
                    CONTEXT_COMPACTION_ITEM_TYPE | SUB_AGENT_ACTIVITY_ITEM_TYPE
                ) {
                    continue;
                }
                if let Some(call) = shared {
                    cut_before_turn = None;
                    steps.clear();
                    key.run_id = call.run_id;
                    if call.settled {
                        continue;
                    }
                }
                owner.run_id = key.run_id;
                let mut rows: Vec<_> = recorded_codex_item(&item, &owner, shells)?
                    .into_iter()
                    .map(|(row, at)| match at {
                        Some(at) => row.with_occurred_at(at),
                        None => row,
                    })
                    .collect();
                if rows.is_empty() && kind == REASONING_ITEM_TYPE {
                    // An item with no public summary contributes no transcript position.
                    continue;
                }
                if shared.is_some() {
                    if rows.len() < 2 {
                        continue;
                    }
                    // A complete native item carries both halves. Only the result
                    // was missing, even if other parallel calls already agreed.
                    rows.remove(0);
                } else if !tool
                    && comparison.step(id, rows.first(), RecordedBlockIdentity::IndexAndAttempt)
                {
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
                let destination = if shared.is_some() {
                    &mut results
                } else {
                    &mut steps
                };
                destination.push(ProviderStep {
                    cut_before_turn: cut_before_turn.take(),
                    item: key,
                    prompt: None,
                    effect,
                    boundary: comparison.boundary(opened),
                    rows,
                });
            }

            Ok((comparison, steps, results, activity))
        },
    )
    .await?;
    let (comparison, steps, mut results, _) = reading;
    results.extend(steps);
    // Freeze possible compaction echoes before comparing the next conversation.
    // For a buffered spawn, keep the real admission and its link to the child's run.
    if let Some(inbound) = inbound
        && results.iter().any(|step| {
            matches!(step.rows.as_slice(), [row] if matches!(row.event_type(),
                SessionEventType::AgentSubagentStarted | SessionEventType::SessionContextCompacted))
        })
    {
        let held = call_codex_session(inbound, |reply| CodexSessionCall::FinishHistoryScan {
            connection: Arc::clone(connection),
            thread_id: thread_id.to_owned(),
            reply,
        })
        .await?;
        if !held.is_empty() {
            results.retain(|step| {
                let [row] = step.rows.as_slice() else {
                    return true;
                };
                if !matches!(
                    row.event_type(),
                    SessionEventType::AgentSubagentStarted
                        | SessionEventType::AgentSubagentCompleted
                ) {
                    return true;
                }
                let Ok((payload, _)) = row.clone().into_read_content() else {
                    return true;
                };
                !read_non_empty_string(&payload, "subagentId").is_some_and(|id| {
                    held.contains(&(id.to_owned(), step.item.provider_id.clone()))
                })
            });
        }
    }
    Ok(comparison.finish(results))
}

/// Read the complete native history for a helper cut. Bind the payload of every
/// item, including prompts and outputs without a corresponding transcript row.
/// Item pages can supply optional lifecycle times separately from the payload.
pub(crate) async fn helper_history(
    connection: &CodexAppServerConnection,
    thread_id: &str,
) -> Result<Vec<(String, Sha256Hex)>, DriverError> {
    fold_turns(
        connection,
        thread_id,
        None,
        Vec::new(),
        |mut history, mut turn| async move {
            for item in &mut turn.items {
                if item_type(item) == Some(CONTEXT_COMPACTION_ITEM_TYPE) {
                    item.remove("id");
                }
                item.remove("startedAtMs");
                item.remove("completedAtMs");
            }
            let items = serde_json::to_value(turn.items).map_err(internal)?;
            history.push((turn.id, digest_canonical_json(&items).map_err(internal)?));
            Ok(history)
        },
    )
    .await
}

/// Pass the accumulated state through each turn in order. Reject missing pages or a changing head.
pub(super) async fn fold_turns<State, Step>(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    stage: Option<&NativeStage>,
    mut state: State,
    mut visit: impl FnMut(State, RecordedItems) -> Step,
) -> Result<State, DriverError>
where
    Step: Future<Output = Result<State, DriverError>>,
{
    let mut turns = HashSet::new();
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    let mut head = None;
    loop {
        check_cancel(stage)?;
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
                head = Some(record_head(connection, thread_id, stage).await?);
            }
            turn.load_items(connection, thread_id, stage).await?;
            last = Some(turn.id.clone());
            state = visit(state, turn).await?;
        }
        if cursor.is_none() {
            if let Some(before) = head
                && (last.as_ref() != Some(&before.0)
                    || record_head(connection, thread_id, stage).await? != before)
            {
                return Err(incomplete());
            }
            return Ok(state);
        }
    }
}

// Let a queued write finish flushing on the shared connection before stopping a transfer.
fn check_cancel(stage: Option<&NativeStage>) -> Result<(), DriverError> {
    stage
        .map_or(Ok(()), NativeStage::check_cancel)
        .map_err(internal)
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
    stage: Option<&NativeStage>,
) -> Result<(String, Option<String>), DriverError> {
    check_cancel(stage)?;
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
        stage: Option<&NativeStage>,
    ) -> Result<(), DriverError> {
        if !self.partial() {
            return Ok(());
        }
        self.items.clear();
        let mut cursor = None;
        let mut cursors = CodexPageCursors::default();
        loop {
            check_cancel(stage)?;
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

/// The app steers a move into an existing turn. Its echo is neither a prompt
/// nor a new opening, even after the in-memory steer has been forgotten.
pub(super) fn is_helper_move_note(item: &Map<String, Value>) -> bool {
    read_non_empty_string(item, "clientId")
        .and_then(|id| QueueItemId::new(id).ok())
        .is_some_and(is_codex_helper_move_note)
}

/// One native prompt shared by full imports and restart comparisons.
pub(super) fn recorded_prompt(
    item: &Map<String, Value>,
    occurred_at: Option<WireInstant>,
) -> Result<Option<RecordedPrompt>, DriverError> {
    let id = read_non_empty_string(item, "id").ok_or_else(incomplete)?;
    let Some(inputs) = item.get("content").and_then(Value::as_array) else {
        return Ok(None);
    };
    let words = inputs
        .iter()
        .filter_map(|input| input.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    let at = recorded_time(item, "startedAtMs").or(occurred_at);
    Ok(RecordedPrompt::new(
        id,
        MessageText::new(words).map_err(internal)?,
        at,
    ))
}

fn recorded_time(item: &Map<String, Value>, key: &str) -> Option<WireInstant> {
    item.get(key)
        .and_then(Value::as_i64)
        .and_then(|time| jiff::Timestamp::from_millisecond(time).ok())
        .and_then(WireInstant::from_timestamp)
}

/// Maps a stored item using the same readers as the live frame stream.
pub(super) fn recorded_codex_item(
    item: &Map<String, Value>,
    run: &CodexRowRun,
    shells: &Arc<[PathBuf]>,
) -> Result<Vec<(SessionEventDraft, Option<WireInstant>)>, DriverError> {
    let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
    let mut rows = Vec::new();
    let mut record = |row: CodexItemRow, key: &str| -> Result<(), DriverError> {
        let at = recorded_time(item, key);
        let body = row.event.body;
        match row.event.row {
            CodexRow::Late(row) => rows.push((recorded_row(row, body).map_err(internal)?, at)),
            CodexRow::Thinking(payload) => {
                let drafts = recorded_thinking(payload, body.as_deref().unwrap_or_default())
                    .map_err(internal)?;
                rows.extend(drafts.into_iter().map(|draft| (draft, at.clone())));
            }
        }
        Ok(())
    };
    if let Some(prose) = read_codex_item_prose(item) {
        if let Some(piece) =
            compose_codex_prose_piece(run, id, prose.row_type, prose.text, ITEM_COMPLETED_METHOD)
        {
            record(piece, "startedAtMs")?;
        }
    } else if let Some(start) = read_codex_tool_start_row(item, run, shells, ITEM_STARTED_METHOD) {
        let opening = start.event.opening_action();
        record(start, "startedAtMs")?;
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
            record(end, "completedAtMs")?;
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
