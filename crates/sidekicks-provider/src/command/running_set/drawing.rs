//! The row of the running-commands list every device draws for one command the set holds.

use sidekicks_contracts::command::{CommandPrompt, RunningCommand};

use super::{CommandRow, RowState};
use crate::command::waiting_checks::WaitingState;

impl CommandRow {
    pub(super) fn foreground(&self) -> bool {
        match self.state {
            RowState::Foreground => true,
            RowState::Background => false,
            RowState::Stopping { was_foreground } => was_foreground,
        }
    }

    pub(super) fn output_held(&self) -> bool {
        self.foreground() && self.start.holds_output_while_waiting
    }
}

/// The row every device draws for `row`.
pub(super) fn drawn_row(row: &CommandRow) -> RunningCommand {
    let waiting = row.facts.waiting.unwrap_or(WaitingState {
        is_waiting: false,
        is_echo_off: false,
    });
    let prompt = row.facts.prompt.as_ref();
    RunningCommand {
        command_id: row.start.command_id.clone(),
        output_id: row.identity,
        opening_sequence: row.opening_sequence,
        input_echo: row.output.input_echo,
        run_id: row.start.run_id,
        tool_call_id: row.start.tool_call_id.clone(),
        name: row.start.name.clone(),
        started_at: row.start.started_at.clone(),
        waiting_in_foreground: row.foreground(),
        can_move_to_background: row.state == RowState::Foreground
            && row.start.can_move_to_background,
        output_held: row.output_held(),
        accepts_input: row.start.accepts_input && !matches!(row.state, RowState::Stopping { .. }),
        waiting_for_input: waiting.is_waiting || prompt.is_some(),
        echo_off: waiting.is_echo_off || prompt.is_some_and(|prompt| prompt.is_masked),
        prompt: prompt.map(|prompt| CommandPrompt {
            prompt_id: prompt.askpass,
            text: prompt.text.clone(),
        }),
    }
}
