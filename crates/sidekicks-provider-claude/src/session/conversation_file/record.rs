//! Claude Code's stored message frames, limited to the chain that reaches the current tip.

use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::Path;

use jiff::Timestamp;
use serde::Deserialize;
use sidekicks_contracts::event::declared_variants::{AdvisorOutcome, AgentOutputPayload};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_policy::read_only_command::is_read_only_command;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::terminal::TurnPosition;
use sidekicks_provider::driver::record_reading::{
    ProviderStep, ReadRecordParams, RecordComparison, RecordReading, StepEffect, recorded_row,
};
use sidekicks_provider::driver::reorder_buffer::ReorderPairingRole;
use sidekicks_provider::run::delivery::LateAppendableRow;
use sidekicks_store::events::session::appender::SessionEventDraft;

use super::{ConversationEntry, read_conversation_lines, read_entries};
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

// Keep only links in the first pass. A rewound branch is still in the file and neither its
// openings nor its tool calls can be used as evidence of the provider's current position.
/// The entries retained by the active branch, optionally limited to one turn.
pub(super) struct ActiveChain {
    /// Only entries reachable from the current tip.
    pub(super) entries: HashSet<String>,
    /// The requested prompt and its immediately following prompt, when present.
    pub(super) selected: Option<(String, Option<String>)>,
}

/// Read parent links before materializing any messages or tool output.
pub(super) async fn active_chain(
    file: &Path,
    position: Option<&TurnPosition>,
) -> Result<ActiveChain, DriverError> {
    let mut links = ChainLinks::default();
    read_entries(file, |entry| {
        links.record(entry);
        ControlFlow::Continue(())
    })
    .await
    .map_err(internal)?;
    Ok(links.active(position))
}

/// The parent index is shared by terminal reads, resume and return.
#[derive(Default)]
pub(super) struct ChainLinks {
    parents: HashMap<String, (Option<String>, bool)>,
    /// The most recent entry in the lead's conversation.
    pub(super) tip: Option<String>,
}

impl ChainLinks {
    /// Remember the active branch without buffering the message bodies.
    pub(super) fn record(&mut self, entry: ConversationEntry) {
        if entry.sidechain == Some(true) {
            return;
        }
        let prompt = entry.is_person_prompt();
        if let Some(id) = entry.uuid {
            if matches!(entry.entry_type.as_deref(), Some("assistant" | "user")) {
                self.tip = Some(id.clone());
            }
            self.parents.insert(id, (entry.parent_uuid, prompt));
        }
    }

    /// Follow only surviving links, optionally through one selected turn.
    pub(super) fn active(self, position: Option<&TurnPosition>) -> ActiveChain {
        let Self {
            mut parents,
            mut tip,
        } = self;
        let mut entries = HashSet::new();
        let mut previous = None;
        let mut selected = None;
        let mut ordinal = 0;
        while let Some(id) = tip {
            let Some((parent, prompt)) = parents.remove(&id) else {
                break;
            };
            tip = parent;
            entries.insert(id.clone());
            if prompt && let Some(position) = position {
                ordinal += 1;
                if position.matches(&id, ordinal) {
                    selected = Some((id, previous));
                    break;
                }
                let following = previous.replace(id.clone());
                if matches!(position, TurnPosition::Latest(_)) {
                    selected = Some((id, following));
                }
            }
        }
        ActiveChain { entries, selected }
    }
}

/// Reads the surviving chain, pairing each tool result with its original call for the compare.
pub(crate) async fn read_claude_record_after(
    file: &Path,
    params: ReadRecordParams,
    shell_lines: &ShellLineReadingBound,
) -> Result<RecordReading, DriverError> {
    let active = active_chain(file, None).await?.entries;
    let run = ClaudeBoundRun {
        run_id: params.run_id,
        binding_id: params.binding_id,
    };
    let mut mapper = ClaudeRecordRows::new(params.session_id, run);
    let mut comparison = RecordComparison::new(&params.anchors);
    let mut opened = params.subagent_id.is_some();
    let mut on_current_run = opened;
    let mut failure = None;
    let mut calls = HashMap::<String, usize>::new();
    let mut steps = Vec::<ProviderStep>::new();
    let mut commands = HashMap::new();
    let input = tokio::fs::File::open(file).await.map_err(internal)?;
    read_conversation_lines::<ConversationEntry>(input, file, 0, |line| {
        let entry = line.entry;
        if !entry.uuid.as_ref().is_some_and(|id| active.contains(id)) {
            return ControlFlow::Continue(());
        }
        if entry.is_person_prompt()
            || entry.attachment.as_ref().is_some_and(|attachment| {
                attachment.attachment_type.as_deref() == Some("queued_command")
            })
        {
            let mut matched = false;
            let mut other_run = false;
            for id in entry
                .merged_send_uuids
                .iter()
                .flat_map(|ids| &ids.0)
                .map(String::as_str)
                .chain(entry.message_id())
            {
                if let Some(run_id) = comparison.opening(id) {
                    matched = true;
                    other_run |= run_id != params.run_id;
                }
            }
            if matched {
                steps.clear();
                commands.clear();
                calls.clear();
                mapper.open.clear();
            }
            opened = matched || params.subagent_id.is_some();
            on_current_run = opened && !other_run;
            return ControlFlow::Continue(());
        }
        if !matches!(entry.entry_type.as_deref(), Some("assistant" | "user")) {
            return ControlFlow::Continue(());
        }
        let mut frame: ClaudeMessageFrame = match serde_json::from_str(line.text) {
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
        for RecordedRow {
            call,
            role,
            advisor_outcome,
            draft: row,
        } in rows
        {
            if role == ReorderPairingRole::Completion {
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
            }
            let id = call
                .as_deref()
                .or_else(|| frame.provider_message_id())
                .unwrap_or_default();
            let effect = if id.is_empty() {
                StepEffect::Unreadable
            } else if !opened {
                StepEffect::Changes
            } else if call.is_none() {
                StepEffect::ReadOnly
            } else {
                match frame.tool_uses().find(|(tool_id, _, _)| *tool_id == id) {
                    Some((_, "Read" | "Glob" | "Grep" | "WebFetch" | "WebSearch" | "LSP", _)) => {
                        StepEffect::ReadOnly
                    }
                    Some((_, "Bash", Some(input))) => {
                        if let Ok(command) = serde_json::from_str::<Command>(input.get()) {
                            commands.insert(id.to_owned(), command.command);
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
    for step in steps {
        comparison.step(step);
    }
    let mut reading = comparison.finish();
    for step in &mut reading.provider_steps {
        if let Some(line) = commands.remove(&step.provider_id) {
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
        if calls.contains_key(&step.provider_id) {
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
