//! Claude Code's stored message frames, limited to the chain that reaches the current tip.

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::Path;

use jiff::Timestamp;
use serde::Deserialize;
use sidekicks_contracts::event::declared_variants::AdvisorOutcome;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageText, QueueItemId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_policy::read_only_command::is_read_only_command;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::RecordedPrompt;
use sidekicks_provider::driver::record_reading::{
    ProviderStep, ReadRecordParams, RecordComparison, RecordReading, RecordedActivity,
    RecordedBlockIdentity, ReorderItemId, SharedCall, StepBoundary, StepEffect, recorded_row,
    recorded_thinking,
};
use sidekicks_provider::driver::reorder_buffer::ReorderPairingRole;
use sidekicks_provider::run::delivery::LateAppendableRow;
use sidekicks_store::events::session::appender::SessionEventDraft;

use super::chain::active_chain;
use super::{ConversationEntry, MessageContent};
use crate::delivery::messages::{
    ClaudeMessageFrame, ClaudeOpenToolCall, read_claude_assistant_rows, read_claude_user_rows,
};
use crate::delivery::run_readings::{ClaudeRow, ClaudeRowDelivery};
use crate::delivery::streamed_blocks::ClaudeBlockPositions;
use crate::run::routes::ClaudeBoundRun;
use crate::session::frame_observation::mcp_tool_calls;

/// The pairing of stored calls and results, independent of any live process's held calls.
pub(super) struct ClaudeRecordRows {
    session_id: SessionId,
    run: ClaudeBoundRun,
    open: HashMap<String, ClaudeOpenToolCall>,
    blocks: ClaudeBlockPositions,
}

/// A server-side result can arrive in an assistant message, even beside its own opening.
pub(super) struct RecordedRow {
    call: Option<String>,
    role: ReorderPairingRole,
    /// The same occurrence already exists in the session log.
    pub(super) shared: bool,
    invocation: Option<SharedCall>,
    advisor_outcome: Option<AdvisorOutcome>,
    /// The row ready for import.
    pub(super) draft: SessionEventDraft,
}

impl ClaudeRecordRows {
    /// Starts an independent transcript read for this run.
    pub(super) fn new(session_id: SessionId, run: ClaudeBoundRun) -> Self {
        Self {
            session_id,
            run,
            open: HashMap::new(),
            blocks: ClaudeBlockPositions::default(),
        }
    }

    /// Keep calls open over a new prompt, including a prompt sent mid-call.
    pub(super) fn continue_on(&mut self, run: ClaudeBoundRun) {
        self.run = run;
    }

    /// Reuses the live row mapping, without keeping tool arguments or settling live file writes.
    pub(super) fn read(
        &mut self,
        frame: &mut ClaudeMessageFrame,
        entry: &ConversationEntry,
        at: Option<Timestamp>,
        mut positions: Option<&mut Positions<'_>>,
    ) -> Result<Vec<RecordedRow>, DriverError> {
        let rows = if entry.entry_type.as_deref() == Some("assistant") {
            let names = mcp_tool_calls(
                frame.tool_uses().map(|(id, name, _)| (id, name)),
                entry.tool_use_meta.as_ref(),
            );
            let rows = read_claude_assistant_rows(
                frame,
                self.session_id,
                &self.run,
                &mut self.open,
                None,
                &names,
                at,
            );
            self.blocks.stamp(self.run.run_id, frame, rows)
        } else {
            read_claude_user_rows(frame, self.session_id, &mut self.open, None, at, false).rows
        };
        let mut recorded = Vec::with_capacity(rows.len());
        for row in rows {
            let mut delivery = ClaudeRowDelivery::of_message(&self.run.binding_id, row, None);
            let mut invocation = None;
            let mut shared = false;
            let mut call = delivery.tool_call_id.map(|id| id.provider_id);
            if let Some(positions) = positions.as_deref_mut()
                && let Some(id) = call.as_deref()
            {
                match &mut delivery.event.row {
                    ClaudeRow::Late(LateAppendableRow::AgentToolCallInvoked(open)) => {
                        let server = open.mcp_server_label.as_ref().map(FreeFormText::as_str);
                        if let Some(owner) = positions.comparison.tool(id, server) {
                            positions.calls.insert(id.to_owned(), owner);
                            invocation = Some(owner);
                            shared = true;
                        }
                    }
                    ClaudeRow::Late(LateAppendableRow::AgentToolCallCompleted(result)) => {
                        if let Some(owner) = positions.calls.remove(id) {
                            result.run_id = owner.run_id;
                            invocation = Some(owner);
                            shared = owner.settled;
                        }
                    }
                    ClaudeRow::Late(LateAppendableRow::AgentToolCallFailed(result)) => {
                        if let Some(owner) = positions.calls.remove(id) {
                            result.run_id = owner.run_id;
                            invocation = Some(owner);
                            shared = owner.settled;
                        }
                    }
                    ClaudeRow::Late(_) | ClaudeRow::AfterRun(_) | ClaudeRow::Thinking(_) => {}
                }
            }
            if let ClaudeRow::Thinking(payload) = &mut delivery.event.row
                && let Some(block) = payload.provider_block
                && let Some(live) = positions.as_ref().and_then(|positions| positions.live)
                && let Some(position) = live.live_thinking.get(&(
                    payload.provider_message_id.as_str().to_owned(),
                    block.index.get(),
                ))
            {
                // A file has no response counter. Restore a known block before splitting
                // the summary, or leave distinct stored attempts untouched.
                let Some(position) = position else {
                    continue;
                };
                payload.provider_block = Some(*position);
            }
            let advisor_outcome =
                if let ClaudeRow::Late(LateAppendableRow::AgentToolCallCompleted(activity)) =
                    &delivery.event.row
                {
                    activity.advisor.as_ref().and_then(|call| call.outcome)
                } else {
                    None
                };
            let body = delivery.event.body;
            let mut prose = positions.as_deref_mut().filter(|_| call.is_none());
            let mut record = |draft: SessionEventDraft| {
                if let Some(positions) = prose.take() {
                    // The file has the assistant blocks but no message_start count. Its
                    // first saved block may have arrived on a later live attempt.
                    shared = positions.comparison.step(
                        frame.provider_message_id().unwrap_or_default(),
                        Some(&draft),
                        RecordedBlockIdentity::Index,
                    );
                }
                recorded.push(RecordedRow {
                    call: call.take(),
                    shared,
                    invocation,
                    role: delivery.pairing_role,
                    advisor_outcome,
                    draft,
                });
            };
            match delivery.event.row {
                ClaudeRow::Late(row) | ClaudeRow::AfterRun(row) => {
                    record(recorded_row(row, body).map_err(internal)?);
                }
                ClaudeRow::Thinking(payload) => {
                    for draft in recorded_thinking(payload, body.as_deref().unwrap_or_default())
                        .map_err(internal)?
                    {
                        record(draft);
                    }
                }
            }
        }
        Ok(recorded)
    }
}

/// One ordered comparison shared by restart and terminal continuation.
pub(super) struct Positions<'a> {
    /// The shared prefix of this branch.
    pub(super) comparison: RecordComparison<'a>,
    calls: HashMap<String, SharedCall>,
    live: Option<&'a RecordedActivity>,
}

impl<'a> Positions<'a> {
    /// Begin matching the selected active branch.
    pub(super) fn new(comparison: RecordComparison<'a>) -> Self {
        Self {
            comparison,
            calls: HashMap::new(),
            live: None,
        }
    }

    /// Claude stores merged sends under the last id and names the parent of a copy.
    pub(super) fn opening(&mut self, entry: &ConversationEntry) -> Option<RunId> {
        self.comparison.expected_opening()?;
        let mut owner = None;
        if let Some(earlier) = &entry.merged_send_uuids {
            for id in &earlier.0 {
                owner = self.comparison.opening(id);
            }
        }
        let id = original(entry)
            .filter(|id| {
                self.comparison
                    .expected_opening()
                    .is_some_and(|expected| QueueItemId::new(id).ok() == Some(expected))
            })
            .or_else(|| entry.message_id())?;
        let current = self.comparison.opening(id)?;
        owner
            .is_none_or(|earlier| earlier == current)
            .then_some(current)
    }
}

fn original(entry: &ConversationEntry) -> Option<&str> {
    entry
        .forked_from
        .as_ref()
        .and_then(|fork| fork.message_uuid.as_deref())
}

/// A queued command can lack a source UUID but still have an entry UUID.
pub(super) fn is_command(entry: &ConversationEntry) -> bool {
    entry
        .attachment
        .as_ref()
        .is_some_and(|attachment| attachment.attachment_type.as_deref() == Some("queued_command"))
}

/// A main transcript prompt holds earlier merged sends followed by the final send.
/// Return only physical IDs, without interpreting tags in the person's words.
pub(crate) fn recorded_prompt_inputs(text: &str) -> Option<Vec<String>> {
    let entry = serde_json::from_str::<ConversationEntry>(text).ok()?;
    let message = entry.message.as_ref()?;
    if !entry.is_person_prompt()
        || entry.is_synthetic == Some(true)
        || entry.parent_tool_use_id.is_some()
        || entry.forked_from.is_some()
        || entry.attachment.is_some()
        || message.role.as_deref() != Some("user")
        || !matches!(
            message.content,
            Some(
                MessageContent::Text
                    | MessageContent::Blocks {
                        has_prompt: true,
                        ..
                    }
            )
        )
    {
        return None;
    }
    let mut ids = entry.merged_send_uuids.map_or_default(|earlier| earlier.0);
    ids.push(entry.uuid?);
    Some(ids)
}

/// Read words only from an actual prompt or an admitted mid-turn command.
pub(super) fn recorded_prompt(
    entry: &ConversationEntry,
    text: &str,
) -> Result<Option<RecordedPrompt>, DriverError> {
    let words = if entry.is_person_prompt() {
        let frame = serde_json::from_str::<ClaudeMessageFrame>(text).map_err(internal)?;
        if frame.is_synthetic() || frame.is_meta() {
            return Ok(None);
        }
        frame.prompt_text()
    } else if is_command(entry) {
        entry
            .attachment
            .as_ref()
            .and_then(|command| command.prompt.clone())
            .unwrap_or_default()
    } else {
        return Ok(None);
    };
    let id = original(entry)
        .or_else(|| entry.message_id())
        .unwrap_or_default();
    let at = entry.timestamp().and_then(WireInstant::from_timestamp);
    Ok(RecordedPrompt::new(
        id,
        MessageText::new(words).map_err(internal)?,
        at,
    ))
}

struct Call {
    boundary: StepBoundary,
    effect: StepEffect,
    command: Option<String>,
}

impl Call {
    fn read(frame: &ClaudeMessageFrame, id: &str, boundary: StepBoundary) -> Self {
        let mut command = None;
        let effect = if boundary.opening.is_none() {
            StepEffect::Changes
        } else {
            match frame.tool_uses().find(|(tool_id, _, _)| *tool_id == id) {
                Some((_, "Read" | "Glob" | "Grep" | "WebFetch" | "WebSearch" | "LSP", _)) => {
                    StepEffect::ReadOnly
                }
                Some((_, "Bash", Some(input))) => {
                    command = serde_json::from_str::<Command>(input.get())
                        .ok()
                        .map(|command| command.command);
                    StepEffect::Changes
                }
                Some(_) => StepEffect::Changes,
                None => StepEffect::Unreadable,
            }
        };
        Self {
            boundary,
            effect,
            command,
        }
    }
}

/// Reads the surviving chain, pairing each tool result with its original call for the compare.
pub(crate) async fn read_claude_record_after(
    file: &Path,
    params: ReadRecordParams,
    shell_lines: &ShellLineReadingBound,
) -> Result<RecordReading, DriverError> {
    let active = active_chain(file, params.subagent_id.as_ref())
        .await
        .map_err(internal)?;
    let run = ClaudeBoundRun {
        run_id: params.run_id,
        binding_id: params.binding_id,
    };
    let mut mapper = ClaudeRecordRows::new(params.session_id, run);
    let mut positions = Positions::new(RecordComparison::new(&params.anchors));
    let live = params.observed.as_ref();
    let mut opened = false;
    let mut on_current_run = opened;
    let mut shared = HashMap::<i64, Call>::new();
    let mut committed = 0;
    let mut failure = None;
    let mut calls = HashMap::<String, usize>::new();
    let mut steps = Vec::<ProviderStep>::new();
    let mut commands = HashMap::new();
    active
        .visit(file, |entry, text| {
            if entry.links.is_compact_summary == Some(true) {
                return ControlFlow::Continue(());
            }
            if entry.is_system_prompt() {
                opened = false;
                on_current_run = false;
            }
            if entry.is_person_prompt() || is_command(&entry) {
                if params.subagent_id.is_some()
                    && entry.is_person_prompt()
                    && positions.comparison.expected_opening().is_none()
                {
                    // The assignment is sent by the spawning agent.
                    opened = false;
                    on_current_run = false;
                    return ControlFlow::Continue(());
                }
                let owner = positions.opening(&entry);
                if owner.is_some() {
                    steps.truncate(committed);
                    opened = true;
                    on_current_run = owner == Some(params.run_id);
                    return ControlFlow::Continue(());
                }
                let prompt = match recorded_prompt(&entry, text) {
                    Ok(Some(prompt)) => prompt,
                    Ok(None) => return ControlFlow::Continue(()),
                    Err(error) => {
                        failure = Some(error);
                        return ControlFlow::Break(());
                    }
                };
                opened = false;
                on_current_run = false;
                if positions.comparison.imported_prompt(&prompt) {
                    steps.truncate(committed);
                } else {
                    steps.push(ProviderStep {
                        cut_before_turn: None,
                        item: ReorderItemId::new(params.run_id, prompt.digest.as_str()),
                        effect: StepEffect::Changes,
                        boundary: positions.comparison.boundary(false),
                        prompt: Some(prompt),
                        rows: Vec::new(),
                    });
                }
                return ControlFlow::Continue(());
            }
            if !matches!(entry.entry_type.as_deref(), Some("assistant" | "user")) {
                return ControlFlow::Continue(());
            }
            let mut frame: ClaudeMessageFrame = match serde_json::from_str(text) {
                Ok(frame) => frame,
                Err(error) => {
                    failure = Some(internal(error));
                    return ControlFlow::Break(());
                }
            };
            if frame.is_synthetic() || frame.is_meta() {
                return ControlFlow::Continue(());
            }
            // A lead turn Claude started itself has no queued opening. Only use its
            // live block evidence after the entire prior record agrees. This does
            // not grant an opening for importing or undoing the turn.
            let follows_record = params.subagent_id.is_none()
                && !positions.comparison.diverged()
                && positions.comparison.through() == params.anchors.len();
            positions.live = (on_current_run || follows_record).then_some(live);
            let rows =
                match mapper.read(&mut frame, &entry, entry.timestamp(), Some(&mut positions)) {
                    Ok(rows) => rows,
                    Err(error) => {
                        failure = Some(error);
                        return ControlFlow::Break(());
                    }
                };
            let at = entry.timestamp().and_then(WireInstant::from_timestamp);
            let boundary = positions.comparison.boundary(opened);
            for row in rows {
                let id = row
                    .call
                    .as_deref()
                    .or_else(|| frame.provider_message_id())
                    .unwrap_or_default();
                if row.shared {
                    if let Some(owner) = row.invocation
                        && !owner.settled
                        && row.role == ReorderPairingRole::Initiation
                    {
                        shared.insert(owner.sequence, Call::read(&frame, id, boundary));
                    }
                    if !positions.comparison.diverged() {
                        steps.truncate(committed);
                    }
                    continue;
                }
                let draft = match &at {
                    Some(time) => row.draft.with_occurred_at(time.clone()),
                    None => row.draft,
                };
                let mut call = match row.role {
                    ReorderPairingRole::Completion => {
                        if let Some(owner) = row.invocation {
                            let Some(call) = shared.remove(&owner.sequence) else {
                                failure = Some(internal(std::io::Error::from(
                                    std::io::ErrorKind::InvalidData,
                                )));
                                return ControlFlow::Break(());
                            };
                            call
                        } else if let Some(index) = calls.remove(id) {
                            let adjacent = index + 1 == steps.len();
                            let step = &mut steps[index];
                            if row.advisor_outcome.is_some()
                                && on_current_run
                                && step.boundary.opening.is_some()
                            {
                                step.effect = StepEffect::ReadOnly;
                            }
                            if adjacent {
                                step.rows.push(draft);
                                continue;
                            }
                            // A prompt or another call arrived between these
                            // frames. Keep the result in its actual position.
                            Call {
                                boundary: step.boundary,
                                effect: step.effect.clone(),
                                command: None,
                            }
                        } else {
                            continue;
                        }
                    }
                    ReorderPairingRole::Initiation => {
                        calls.insert(id.to_owned(), steps.len());
                        Call::read(&frame, id, boundary)
                    }
                    ReorderPairingRole::Unpaired => {
                        // A later sibling must stay outside an already imported step.
                        if let Some(last) = steps.last_mut().filter(|step| {
                            step.item.provider_id == id
                                && step.rows.last().is_some_and(|prior| {
                                    prior.event_type() == draft.event_type()
                                        && prior.provider_block() == draft.provider_block()
                                })
                        }) {
                            last.rows.push(draft);
                            continue;
                        }
                        Call {
                            boundary,
                            effect: if id.is_empty() {
                                StepEffect::Unreadable
                            } else if opened {
                                StepEffect::ReadOnly
                            } else {
                                StepEffect::Changes
                            },
                            command: None,
                        }
                    }
                };
                if let Some(command) = call.command {
                    commands.insert(steps.len(), command);
                }
                if row.advisor_outcome.is_some()
                    && call.boundary.opening.is_some()
                    && row
                        .invocation
                        .is_some_and(|owner| owner.run_id == params.run_id)
                {
                    call.effect = StepEffect::ReadOnly;
                }
                steps.push(ProviderStep {
                    cut_before_turn: None,
                    item: ReorderItemId::new(
                        row.invocation.map_or(params.run_id, |owner| owner.run_id),
                        id,
                    ),
                    prompt: None,
                    effect: call.effect,
                    boundary: call.boundary,
                    rows: vec![draft],
                });
                if row.invocation.is_some() {
                    // A later matching reply may discard provisional thinking,
                    // but it cannot erase a result missing from the log.
                    committed = steps.len();
                }
            }
            ControlFlow::Continue(())
        })
        .await
        .map_err(internal)?;
    if let Some(error) = failure {
        return Err(error);
    }
    let mut reading = positions.comparison.finish(steps);
    for (index, step) in reading.provider_steps.iter_mut().enumerate() {
        if let Some(line) = commands.remove(&index) {
            step.effect = shell_lines
                .read(line.len(), move |reader| {
                    if is_read_only_command(reader, &line, &[] as &[&Path]) {
                        StepEffect::ReadOnlyCommand(line.into())
                    } else {
                        StepEffect::Changes
                    }
                })
                .await
                .map_err(internal)?;
        }
        if calls.get(&step.item.provider_id) == Some(&index) {
            step.effect = StepEffect::Unreadable;
        }
    }
    Ok(reading)
}

#[derive(Deserialize)]
struct Command {
    command: String,
}

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> DriverError {
    DriverError::Internal(Box::new(error))
}
