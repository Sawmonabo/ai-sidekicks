//! A Codex command's row in the session's running commands: added at its item's start with its
//! agent waiting on it, fed its output as it prints, moved to the background at the agent's first
//! check of its output or else at its turn's end, and ended by its own item's end, so a command
//! outlives its turn's end and its service's exit until Codex reports it done; a relayed command
//! whose service was restarted is ended by the relay at its process's end instead. A relayed
//! command's row is keyed by the executor's own process id, which its wrapper pairs by, and takes
//! input as its start says.

use jiff::Timestamp;
use serde_json::{Map, Value};
use sidekicks_contracts::command::{CommandId, ExitCode};
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::port::running_command_publisher::{
    CommandStart, ProviderCommandEnd, ProviderCommandOutcome, RunningCommandPublisher,
};
use sidekicks_provider::record_readers::read_non_empty_string;

use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::rows::{CODEX_FAILED_ITEM_STATUSES, CodexRowRun};
use crate::session::state::CodexSessionRecord;

impl CodexFrameDelivery {
    /// Adds the command item `item_id` started on `run` at `started_at_ms`, in Unix milliseconds,
    /// to the session's running commands, its agent waiting on it, and answers its row's start; an
    /// item with no command text or an id outside the command id's bounds draws no row.
    pub(super) fn publish_command_started(
        &self,
        record: &CodexSessionRecord,
        item: &Map<String, Value>,
        item_id: &str,
        run: &CodexRowRun,
        started_at_ms: u64,
    ) -> Option<CommandStart> {
        let command_id = CommandId::new(item_id.to_owned());
        let name = read_non_empty_string(item, "command")
            .and_then(|command| NonEmptyText::new(command.to_owned()));
        let (command_id, name) = command_id.zip(name)?;
        // The relay holds a command it started before Codex reports the command's item.
        let relayed = record
            .service
            .exec_relay()
            .and_then(|relay| relay.relayed_command(record.session_id, &command_id));
        // The command's item is its tool call, under the same id.
        let tool_call_id = ToolCallId::new(item_id.to_owned())
            .inspect_err(|_| {
                tracing::warn!(
                    session_id = %record.session_id,
                    item_id = %item_id,
                    "a Codex command's item id is not one a tool call can carry, so its ending \
                     names no call"
                );
            })
            .ok();
        let start = CommandStart {
            session_id: record.session_id,
            command_id,
            run_id: run.run_id,
            tool_call_id,
            binding_id: run.binding_id.clone(),
            name,
            started_at: instant_at(started_at_ms),
            line: None,
            process_id: relayed
                .as_ref()
                .map(|command| command.executor_process_id.clone()),
            // The agent waits on a command until it first checks its output or its turn ends;
            // Codex offers no request that moves a running command.
            is_backgrounded: false,
            can_move_to_background: false,
            holds_output_while_waiting: false,
            // Only the relay writes to a command, one whose start keeps its input.
            accepts_input: relayed.is_some_and(|command| command.accepts_input),
        };
        if let Some(publisher) = self.dependencies.command_output.port() {
            publisher.command_started(start.clone());
        }
        Some(start)
    }

    /// Moves the command the agent checked to the background at its first check: Codex's
    /// `terminalInteraction`, which hands the command's output back to the agent, whether or not it
    /// also writes input. A later check, or one of a command no row holds, changes nothing.
    pub(super) fn deliver_command_check(
        &self,
        record: &mut CodexSessionRecord,
        members: &Map<String, Value>,
    ) {
        let Some((thread_id, item_id)) = read_non_empty_string(members, "threadId")
            .zip(read_non_empty_string(members, "itemId"))
        else {
            return;
        };
        let start = record
            .delivery
            .running_command_by_item_id
            .get_mut(item_id)
            .filter(|command| command.thread_id == thread_id)
            .and_then(|command| command.waited_on_start.take());
        if let Some(start) = start {
            self.publish_moved_to_background(start);
        }
    }

    /// Moves to the background each command still running that the agent never checked, as the
    /// turn that started it ends: `ended_turn`'s conversation and turn, or every turn for `None`,
    /// when the service's process ended them all.
    pub(crate) fn move_unchecked_commands_to_background(
        &self,
        record: &mut CodexSessionRecord,
        ended_turn: Option<(&str, &str)>,
    ) {
        let starts: Vec<CommandStart> = record
            .delivery
            .running_command_by_item_id
            .values_mut()
            .filter(|command| {
                ended_turn.is_none_or(|(thread_id, turn_id)| {
                    command.thread_id == thread_id && command.turn_id == turn_id
                })
            })
            .filter_map(|command| command.waited_on_start.take())
            .collect();
        for start in starts {
            self.publish_moved_to_background(start);
        }
    }

    fn publish_moved_to_background(&self, start: CommandStart) {
        if let Some(publisher) = self.dependencies.command_output.port() {
            publisher.command_moved_to_background(start);
        }
    }

    /// Ends the running command with the same duration as its tool row.
    pub(super) fn publish_command_ended(
        &self,
        record: &CodexSessionRecord,
        item: &Map<String, Value>,
        item_id: &str,
        duration_ms: Option<SafeInt<0>>,
    ) {
        let Some(command_id) = CommandId::new(item_id.to_owned()) else {
            return;
        };
        if let Some(relay) = record.service.exec_relay() {
            relay.command_completed(&command_id);
        }
        let Some(publisher) = self.dependencies.command_output.port() else {
            return;
        };
        let (exit_code, outcome) = read_command_result(item);
        publisher.command_ended(
            record.session_id,
            command_id,
            ProviderCommandEnd {
                exit_code,
                outcome,
                duration_ms,
                summary: None,
            },
        );
    }

    /// Publishes a command's output as it prints to the running-commands stream, never stored; the
    /// whole output lands on the command's own end.
    pub(super) fn deliver_command_output(
        &self,
        record: &CodexSessionRecord,
        members: &Map<String, Value>,
    ) {
        let Some(publisher) = self.dependencies.command_output.port() else {
            return;
        };
        // An item id outside the command id's bounds names no row the stream could show it in.
        let command_id = read_non_empty_string(members, "itemId")
            .and_then(|item_id| CommandId::new(item_id.to_owned()));
        let data = members.get("delta").and_then(Value::as_str);
        if let Some((command_id, data)) = command_id.zip(data) {
            publisher.publish_output(record.session_id, command_id, data.to_owned());
        }
    }
}

/// The running command and the transcript use the same exit code and provider status. Codex
/// can report a completed command without an exit code, including in a saved turn.
pub(super) fn read_command_result(
    item: &Map<String, Value>,
) -> (Option<ExitCode>, Option<ProviderCommandOutcome>) {
    let exit_code = item
        .get("exitCode")
        .and_then(Value::as_i64)
        .and_then(ExitCode::new);
    let status = read_non_empty_string(item, "status");
    let outcome = if status.is_some_and(|status| CODEX_FAILED_ITEM_STATUSES.contains(&status))
        || exit_code.is_some_and(|code| code.get() != 0)
    {
        Some(ProviderCommandOutcome::Failed)
    } else {
        (status == Some("completed")).then_some(ProviderCommandOutcome::Finished)
    };
    (exit_code, outcome)
}

// The instant `milliseconds` after the Unix epoch names, the clock's own for one past jiff's range.
fn instant_at(milliseconds: u64) -> WireInstant {
    i64::try_from(milliseconds)
        .ok()
        .and_then(|milliseconds| Timestamp::from_millisecond(milliseconds).ok())
        .and_then(WireInstant::from_timestamp)
        .unwrap_or_else(WireInstant::now)
}
