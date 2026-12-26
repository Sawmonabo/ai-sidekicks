//! Claude Code's stored message frames, limited to the chain that reaches the current tip.

use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::Path;

use jiff::Timestamp;
use serde::Deserialize;
use sidekicks_contracts::event::declared_variants::AgentOutputPayload;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_policy::read_only_command::is_read_only_command;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::record_reading::{
    ProviderStep, ReadRecordParams, RecordComparison, RecordReading, StepEffect, recorded_row,
};
use sidekicks_store::events::session::appender::SessionEventDraft;

use super::{ConversationEntry, read_conversation_lines, read_entries};
use crate::delivery::messages::{
    ClaudeMessageFrame, ClaudeOpenToolCall, read_claude_assistant_rows, read_claude_user_rows,
};
use crate::delivery::run_readings::{ClaudeRow, ClaudeRowDelivery};
use crate::run::routes::ClaudeBoundRun;

/// The pairing of stored calls and results, independent of any live process's held calls.
pub(crate) struct ClaudeRecordRows {
    session_id: SessionId,
    run: ClaudeBoundRun,
    open: HashMap<String, ClaudeOpenToolCall>,
}

impl ClaudeRecordRows {
    /// Starts an independent transcript read for this run.
    pub(crate) fn new(session_id: SessionId, run: ClaudeBoundRun) -> Self {
        Self {
            session_id,
            run,
            open: HashMap::new(),
        }
    }

    /// Reuses the live row mapping, without keeping tool arguments or settling live file writes.
    pub(crate) fn read(
        &mut self,
        frame: &mut ClaudeMessageFrame,
        is_assistant: bool,
        at: Timestamp,
    ) -> Result<Vec<(Option<String>, SessionEventDraft)>, DriverError> {
        let rows = if is_assistant {
            read_claude_assistant_rows(
                frame,
                self.session_id,
                &self.run,
                &mut self.open,
                None,
                &[],
                at,
            )
        } else {
            read_claude_user_rows(frame, self.session_id, &mut self.open, None, at, false).rows
        };
        rows.into_iter()
            .map(|row| {
                let delivery = ClaudeRowDelivery::of_message(&self.run.binding_id, row, None);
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
                Ok((delivery.tool_call_id, draft))
            })
            .collect()
    }
}

// Keep only links in the first pass. A rewound branch is still in the file and neither its
// openings nor its tool calls can be used as evidence of the provider's current position.
/// Reads the entry ids along the surviving chain for recovery and import.
pub(crate) async fn active_chain(file: &Path) -> Result<HashSet<String>, DriverError> {
    let mut parents = HashMap::new();
    let mut tip = None;
    read_entries(file, |entry| {
        if let Some(id) = entry.uuid {
            if matches!(entry.entry_type.as_deref(), Some("assistant" | "user")) {
                tip = Some(id.clone());
            }
            parents.insert(id, entry.parent_uuid);
        }
        ControlFlow::Continue(())
    })
    .await
    .map_err(internal)?;
    let mut active = HashSet::new();
    while let Some(id) = tip {
        tip = parents.remove(&id).flatten();
        active.insert(id);
    }
    Ok(active)
}

#[derive(Deserialize)]
struct FrameTime {
    timestamp: Option<String>,
}

/// Reads the surviving chain, pairing each tool result with its original call for the compare.
pub(crate) async fn read_claude_record_after(
    file: &Path,
    params: ReadRecordParams,
    shell_lines: &ShellLineReadingBound,
) -> Result<RecordReading, DriverError> {
    let active = active_chain(file).await?;
    let run = ClaudeBoundRun {
        run_id: params.run_id,
        binding_id: params.binding_id,
    };
    let mut mapper = ClaudeRecordRows::new(params.session_id, run);
    let mut comparison = RecordComparison::new(&params.anchors);
    let mut opened = params.subagent_id.is_some();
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
            if let Some(merged) = &entry.merged_send_uuids {
                for id in &merged.0 {
                    matched |= comparison.opening(id);
                }
            }
            if let Some(id) = entry.message_id() {
                matched |= comparison.opening(id);
            }
            if matched {
                steps.clear();
                commands.clear();
                calls.clear();
                mapper.open.clear();
            }
            opened = matched || params.subagent_id.is_some();
            return ControlFlow::Continue(());
        }
        let assistant = match entry.entry_type.as_deref() {
            Some("assistant") => true,
            Some("user") => false,
            _ => return ControlFlow::Continue(()),
        };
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
        let at = serde_json::from_str::<FrameTime>(line.text)
            .ok()
            .and_then(|time| time.timestamp?.parse().ok())
            .unwrap_or(Timestamp::UNIX_EPOCH);
        let rows = match mapper.read(&mut frame, assistant, at) {
            Ok(rows) => rows,
            Err(error) => {
                failure = Some(error);
                return ControlFlow::Break(());
            }
        };
        for (call, row) in rows {
            if !assistant {
                if let Some(index) = call.and_then(|id| calls.remove(&id)) {
                    steps[index].rows.push(row);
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
