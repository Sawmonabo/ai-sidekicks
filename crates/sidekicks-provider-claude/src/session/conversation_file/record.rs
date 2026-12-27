//! Claude Code's stored message frames, limited to the chain that reaches the current tip.

use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::Path;

use jiff::Timestamp;
use serde::Deserialize;
use sidekicks_contracts::event::declared_variants::{AdvisorOutcome, AgentOutputPayload};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_policy::read_only_command::is_read_only_command;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::record_reading::{
    ProviderStep, ReadRecordParams, RecordComparison, RecordReading, StepEffect, recorded_row,
};
use sidekicks_provider::driver::reorder_buffer::ReorderPairingRole;
use sidekicks_provider::run::delivery::LateAppendableRow;
use sidekicks_store::events::session::appender::SessionEventDraft;

use super::ConversationEntry;
use super::chain::active_chain;
use crate::delivery::messages::{
    ClaudeMessageFrame, ClaudeOpenToolCall, read_claude_assistant_rows, read_claude_user_rows,
};
use crate::delivery::run_readings::{ClaudeRow, ClaudeRowDelivery};
use crate::run::routes::ClaudeBoundRun;
use crate::session::frame_observation::mcp_tool_calls;

/// The pairing of stored calls and results, independent of any live process's held calls.
pub(super) struct ClaudeRecordRows {
    session_id: SessionId,
    run: ClaudeBoundRun,
    open: HashMap<String, ClaudeOpenToolCall>,
}

/// A server-side result can arrive in an assistant message, even beside its own opening.
pub(super) struct RecordedRow {
    call: Option<String>,
    role: ReorderPairingRole,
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
        }
    }

    /// Reuses the live row mapping, without keeping tool arguments or settling live file writes.
    pub(super) fn read(
        &mut self,
        frame: &mut ClaudeMessageFrame,
        entry: &ConversationEntry,
        at: Option<Timestamp>,
    ) -> Result<Vec<RecordedRow>, DriverError> {
        let rows = if entry.entry_type.as_deref() == Some("assistant") {
            let names = mcp_tool_calls(
                frame.tool_uses().map(|(id, name, _)| (id, name)),
                entry.tool_use_meta.as_ref(),
            );
            read_claude_assistant_rows(
                frame,
                self.session_id,
                &self.run,
                &mut self.open,
                None,
                &names,
                at,
            )
        } else {
            read_claude_user_rows(frame, self.session_id, &mut self.open, None, at, false).rows
        };
        rows.into_iter()
            .map(|row| {
                let delivery = ClaudeRowDelivery::of_message(&self.run.binding_id, row, None);
                let advisor_outcome = match &delivery.event.row {
                    ClaudeRow::Late(LateAppendableRow::AgentToolCallCompleted(activity)) => {
                        activity.advisor.as_ref().and_then(|call| call.outcome)
                    }
                    _ => None,
                };
                let body = delivery.event.body;
                let draft = match delivery.event.row {
                    ClaudeRow::Late(row) | ClaudeRow::AfterRun(row) => {
                        recorded_row(row, body).map_err(internal)?
                    }
                    ClaudeRow::Thinking(payload) => SessionEventDraft::of_session(
                        self.session_id,
                        &SessionEvent::AgentThinkingUpdated(AgentOutputPayload::Run(payload)),
                    )
                    .map_err(internal)?
                    .with_content_body(body.unwrap_or_default()),
                };
                Ok(RecordedRow {
                    call: delivery.tool_call_id.map(|id| id.provider_id),
                    role: delivery.pairing_role,
                    advisor_outcome,
                    draft,
                })
            })
            .collect()
    }
}

/// Claude writes one prompt under its last submitted id. The preceding
/// members are listed in delivery order. A copied entry also names its parent.
pub(super) struct Prompt {
    earlier: Vec<String>,
    id: String,
    copied: Option<String>,
}

impl Prompt {
    pub(super) fn of(entry: &ConversationEntry) -> Option<Self> {
        if !entry.is_person_prompt() && entry.queued_command_id().is_none() {
            return None;
        }
        Some(Self {
            earlier: entry
                .merged_send_uuids
                .as_ref()
                .map(|ids| ids.0.clone())
                .unwrap_or_default(),
            id: entry.message_id()?.to_owned(),
            copied: entry
                .forked_from
                .as_ref()
                .and_then(|fork| fork.message_uuid.clone()),
        })
    }

    pub(super) fn compare(&self, comparison: &mut RecordComparison<'_>) -> Option<RunId> {
        let mut owner = None;
        for id in &self.earlier {
            owner = comparison.opening(id);
        }
        let id = self
            .copied
            .as_deref()
            .filter(|id| {
                comparison
                    .expected_opening()
                    .is_some_and(|expected| QueueItemId::new(id).ok() == Some(expected))
            })
            .unwrap_or(&self.id);
        let current = comparison.opening(id)?;
        owner
            .is_none_or(|earlier| earlier == current)
            .then_some(current)
    }
}

/// A response can span entries on either side of a call. The daemon
/// records one position per message within the turn, and one per call.
pub(super) struct Step {
    id: String,
    call: bool,
    kind: SessionEventType,
}

impl Step {
    pub(super) fn of(row: &RecordedRow, frame: &ClaudeMessageFrame) -> Option<Self> {
        if row.role == ReorderPairingRole::Completion {
            return None;
        }
        Some(Self {
            id: row
                .call
                .as_deref()
                .or_else(|| frame.provider_message_id())
                .unwrap_or_default()
                .to_owned(),
            call: row.call.is_some(),
            kind: row.draft.event_type(),
        })
    }

    pub(super) fn shared(
        &self,
        comparison: &mut RecordComparison<'_>,
        messages: &mut HashSet<(SessionEventType, String)>,
    ) -> bool {
        if !comparison.diverged() && !self.call && messages.contains(&(self.kind, self.id.clone()))
        {
            return true;
        }
        if !comparison.step(&self.id, Some(self.kind)) {
            return false;
        }
        if !self.call {
            messages.insert((self.kind, self.id.clone()));
        }
        true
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
    let mut comparison = RecordComparison::new(&params.anchors);
    let mut opened = params.subagent_id.is_some();
    let mut on_current_run = opened;
    let mut messages = HashSet::new();
    let mut failure = None;
    let mut calls = HashMap::<String, usize>::new();
    let mut steps = Vec::<ProviderStep>::new();
    let mut commands = HashMap::new();
    active
        .visit(file, |entry, text| {
            if entry.links.is_compact_summary == Some(true) {
                return ControlFlow::Continue(());
            }
            if let Some(prompt) = Prompt::of(&entry) {
                messages.clear();
                let owner = if params.subagent_id.is_some() {
                    Some(params.run_id)
                } else {
                    prompt.compare(&mut comparison)
                };
                if owner.is_some() && params.subagent_id.is_none() {
                    // Only provisional thinking fragments can precede another match.
                    steps.clear();
                }
                opened = owner.is_some();
                on_current_run = owner == Some(params.run_id);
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
            let rows = match mapper.read(&mut frame, &entry, entry.timestamp()) {
                Ok(rows) => rows,
                Err(error) => {
                    failure = Some(error);
                    return ControlFlow::Break(());
                }
            };
            let at = entry.timestamp().and_then(WireInstant::from_timestamp);
            for row in rows {
                let step = Step::of(&row, &frame);
                let RecordedRow {
                    call,
                    advisor_outcome,
                    draft,
                    ..
                } = row;
                let row = match &at {
                    Some(time) => draft.with_occurred_at(time.clone()),
                    None => draft,
                };
                let Some(step) = step else {
                    if let Some(index) = call.and_then(|id| calls.remove(&id)) {
                        let step = &mut steps[index];
                        // Only an actual native result confirms that the paired server call was
                        // a consultation. An unresolved or foreign call keeps its original effect.
                        if advisor_outcome.is_some()
                            && on_current_run
                            && step.is_opened_by_daemon_message
                        {
                            step.effect = StepEffect::ReadOnly;
                        }
                        step.rows.push(row);
                    }
                    continue;
                };
                if step.shared(&mut comparison, &mut messages) {
                    steps.clear();
                    continue;
                }
                let id = step.id.as_str();
                let effect = if id.is_empty() {
                    StepEffect::Unreadable
                } else if !opened {
                    StepEffect::Changes
                } else if call.is_none() {
                    StepEffect::ReadOnly
                } else {
                    match frame.tool_uses().find(|(tool_id, _, _)| *tool_id == id) {
                        Some((
                            _,
                            "Read" | "Glob" | "Grep" | "WebFetch" | "WebSearch" | "LSP",
                            _,
                        )) => StepEffect::ReadOnly,
                        Some((_, "Bash", Some(input))) => {
                            if let Ok(command) = serde_json::from_str::<Command>(input.get()) {
                                commands.insert(steps.len(), command.command);
                            }
                            StepEffect::Changes
                        }
                        Some(_) => StepEffect::Changes,
                        None => StepEffect::Unreadable,
                    }
                };
                if call.is_some() {
                    calls.insert(id.to_owned(), steps.len());
                } else if let Some(last) = steps.last_mut().filter(|last| last.provider_id == id) {
                    last.rows.push(row);
                    continue;
                }
                steps.push(ProviderStep {
                    cut_before_turn: None,
                    provider_id: id.to_owned(),
                    effect,
                    is_opened_by_daemon_message: opened,
                    rows: vec![row],
                });
            }
            ControlFlow::Continue(())
        })
        .await
        .map_err(internal)?;
    if let Some(error) = failure {
        return Err(error);
    }
    let mut reading = comparison.finish(steps);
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
        if calls.get(&step.provider_id) == Some(&index) {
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
