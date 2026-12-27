//! Pair a command with the committed invocation, in either delivery order. Tool results can
//! precede the command's own ending. Reusing the tool id must never move an existing pairing.

use std::collections::VecDeque;
use std::sync::LazyLock;

use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::transcript::run_facts::RunStateEventType;
use sidekicks_contracts::transcript::turn_attribution::transcript_tool_call_id_of;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::events::session::followers::CommittedEvent;

use super::{RunningCommandSets, SessionCommands, should_wait_for_child};
use crate::driver::agent_tools::SHELL_RUN;
use crate::mcp::tool_name::compose_tool_server_tool_name;
use crate::port::running_command_publisher::CommandStart;
use crate::tool_server_name::DAEMON_TOOL_SERVER_NAME;

/// Bound the calls awaiting a provider task and the corresponding invocation positions.
pub const COMMAND_CALLS_KEPT: usize = 64;

static SHELL_TOOL: LazyLock<String> =
    LazyLock::new(|| compose_tool_server_tool_name(DAEMON_TOOL_SERVER_NAME, SHELL_RUN));

#[derive(Default)]
pub(super) struct Openings(VecDeque<(RunId, String, SafeInt<0>)>);

impl Openings {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn take(&mut self, start: &CommandStart) -> Option<SafeInt<0>> {
        let sequence = self.remove(start.run_id, start.tool_call_id.as_ref()?.as_str())?;
        start.expected_invocation.is_none().then_some(sequence)
    }

    fn remove(&mut self, run_id: RunId, id: &str) -> Option<SafeInt<0>> {
        let index = self
            .0
            .iter()
            .position(|(run, tool, _)| *run == run_id && tool == id)?;
        self.0.remove(index).map(|(_, _, sequence)| sequence)
    }
}

impl RunningCommandSets {
    /// Called by the shell's existing commit follower. Retain only a bounded set of pending
    /// command call ids and their positions, never arguments or output.
    pub fn observe_command_event(&self, event: &CommittedEvent) {
        let envelope = &event.envelope;
        let kind = envelope.event_type();
        let Some(run) = envelope.run() else { return };
        let run_id = run.run_id;
        let session = envelope.session_id();
        let state = RunStateEventType::try_from(kind)
            .ok()
            .map(RunStateEventType::state);
        let run_ended = kind == SessionEventType::AgentRunRolledBack
            || state.is_some_and(RunState::is_terminal);
        if run_ended || state.is_some_and(|state| !should_wait_for_child(state)) {
            let mut sessions = self.lock();
            if let Some(commands) = sessions.get_mut(&session) {
                if run_ended {
                    commands.openings.0.retain(|(run, _, _)| *run != run_id);
                }
                if commands.waits.retire_waits(run_id, run_ended) {
                    commands.publish_commands();
                }
                SessionCommands::prune(&mut sessions, session);
            }
            return;
        }
        let opening = kind == SessionEventType::AgentToolCallInvoked;
        if !opening
            && !matches!(
                kind,
                SessionEventType::AgentToolCallCompleted | SessionEventType::AgentToolCallFailed
            )
        {
            return;
        }
        let payload = envelope.payload();
        let Some(id) = transcript_tool_call_id_of(Some(envelope.category()), payload) else {
            return;
        };
        let tool = payload.get("toolName").and_then(|name| name.as_str());
        let action = payload
            .get("action")
            .and_then(|action| action.get("kind"))
            .and_then(|kind| kind.as_str());
        let is_action = |kind: ToolCallActionKind| action == Some(kind.into());
        let command = is_action(ToolCallActionKind::Command);
        // Dynamic and foreign MCP tools can have the same bare name as a native item.
        let shell = tool == Some(SHELL_TOOL.as_str())
            && is_action(ToolCallActionKind::Tool)
            && payload.get("mcpServerLabel").is_none();
        let native = command
            || is_action(ToolCallActionKind::FileRead)
            || is_action(ToolCallActionKind::Search);
        let mut sessions = self.lock();
        if let Some(commands) = sessions.get_mut(&session) {
            commands.openings.remove(run_id, id);
            if opening {
                // An item can start before the provider's reorder buffer releases its opening.
                let mut matching = commands.rows.iter_mut().filter(|row| {
                    row.start.run_id == run_id
                        && row.opening_sequence.is_none()
                        && (row.shell.is_some() && shell
                            || native
                                && row
                                    .start
                                    .expected_invocation
                                    .is_some_and(|name| Some(name) == tool))
                        && row
                            .start
                            .tool_call_id
                            .as_ref()
                            .is_some_and(|call| call.as_str() == id)
                });
                if let Some(row) = matching.next() {
                    if matching.next().is_none() {
                        row.opening_sequence = Some(event.sequence);
                        commands.publish_commands();
                    }
                    return;
                }
            }
        }
        if !opening {
            SessionCommands::prune(&mut sessions, session);
            return;
        }
        // Only a native command or a shared shell can acquire a command row after invocation.
        if shell || command {
            let pending = &mut sessions.entry(session).or_default().openings.0;
            if pending.len() == COMMAND_CALLS_KEPT {
                pending.pop_front();
            }
            pending.push_back((run_id, id.to_owned(), event.sequence));
        } else {
            SessionCommands::prune(&mut sessions, session);
        }
    }
}
