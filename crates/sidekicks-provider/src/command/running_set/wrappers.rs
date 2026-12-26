//! What a command channel's wrappers and askpasses report to their session's set: a wrapper's
//! start pairs it with its command's row, and its output, exit, input waits and prompts then reach
//! that row until the wrapper is let go. A wrapper is stopped through the channel its process is
//! followed on, paired or not.

use std::io;
use std::sync::Arc;

use jiff::Timestamp;
use sidekicks_contracts::command::{CommandId, ExitCode};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::NonEmptyText;
use tokio::sync::watch;

use super::{
    OpenPrompt, PromptAnswer, RowWrapper, RunningCommandSets, UnpairedWrapper, WrapperCommand,
    WrapperExit, WrapperFacts, is_channel_row, row_runs,
};
use crate::command::channel::PartyId;
use crate::command::channel::endpoint::CommandEndpoint;
use crate::command::channel::stop::{COMMAND_STOP_WAIT, StoppedCommandParties};
use crate::command::waiting_checks::WaitingState;
use crate::port::running_command_publisher::RunningCommandStart;

impl RunningCommandSets {
    /// Pairs the wrapper `party`, which came through the channel of the process that runs
    /// `apart_run` alone or, for `None`, of the session's own process, with its command's row among
    /// that process's rows. Channels with tool-call notes use the confirmed call id. Other
    /// channels identify the process or supply a line. A wrapper whose row is not known yet
    /// waits for it. Answers the signal raised once it pairs, which its output waits on.
    pub(crate) fn wrapper_started(
        &self,
        session_id: SessionId,
        party: PartyId,
        apart_run: Option<RunId>,
        command: WrapperCommand,
    ) -> watch::Receiver<bool> {
        let mut sessions = self.lock();
        let commands = sessions.entry(session_id).or_default();
        let found = commands.rows.iter_mut().find(|row| {
            row.wrapper == RowWrapper::Waiting
                && is_channel_row(row, apart_run, &commands.apart_runs)
                && row_runs(row, &command)
        });
        let (paired, is_paired) = watch::channel(found.is_some());
        match found {
            Some(row) => row.wrapper = RowWrapper::Paired(party),
            None => commands.unpaired.push(UnpairedWrapper {
                party,
                admitted_at: Timestamp::now(),
                apart_run,
                command,
                facts: WrapperFacts::default(),
                paired,
            }),
        }
        is_paired
    }

    /// Output the wrapper `party` read from its command, kept in its row's live tail; dropped for a
    /// wrapper not paired.
    pub(crate) fn wrapper_output(&self, session_id: SessionId, party: PartyId, data: &str) {
        let mut sessions = self.lock();
        let Some(commands) = sessions.get_mut(&session_id) else {
            return;
        };
        if let Some(index) = commands
            .rows
            .iter()
            .position(|row| row.wrapper == RowWrapper::Paired(party))
        {
            commands.publish_output(index, data);
        }
    }

    /// The wrapper `party`'s command exited with `exit_code`, which its row's ending takes when
    /// the provider gives none.
    pub(crate) fn wrapper_exited(
        &self,
        session_id: SessionId,
        party: PartyId,
        exit_code: Option<ExitCode>,
    ) {
        self.update_wrapper(session_id, party, |facts| {
            facts.exit = Some(WrapperExit { code: exit_code });
            facts.prompt.take().is_some()
        });
    }

    /// What the wrapper `party`'s command's input wait now reads.
    pub(crate) fn waiting_read(&self, session_id: SessionId, party: PartyId, state: WaitingState) {
        self.update_wrapper(session_id, party, |facts| {
            let changed = facts.waiting != Some(state);
            facts.waiting = Some(state);
            changed
        });
    }

    /// Opens the askpass `askpass`'s prompt on the wrapper `party`'s command, in its own words,
    /// masked when its kind is; `answer` takes the person's answer, and answers empty at once for a
    /// wrapper the set holds nothing of or whose input the person ended.
    pub(crate) fn prompt_opened(
        &self,
        session_id: SessionId,
        party: PartyId,
        askpass: PartyId,
        text: NonEmptyText,
        is_masked: bool,
        answer: PromptAnswer,
    ) {
        self.update_wrapper(session_id, party, |facts| {
            // `answer` drops unused here, answering empty, so a retry after the end raises nothing.
            if facts.is_input_ended {
                return false;
            }
            facts.prompt = Some(OpenPrompt {
                askpass,
                text,
                is_masked,
                answer,
            });
            true
        });
    }

    /// Closes the prompt the askpass `askpass` opened on the wrapper `party`'s command, unanswered,
    /// once that askpass ended.
    pub(crate) fn prompt_ended(&self, session_id: SessionId, party: PartyId, askpass: PartyId) {
        self.update_wrapper(session_id, party, |facts| {
            let is_its_prompt = facts
                .prompt
                .as_ref()
                .is_some_and(|prompt| prompt.askpass == askpass);
            if is_its_prompt && let Some(prompt) = facts.prompt.take() {
                prompt.answer.dismiss();
            }
            is_its_prompt
        });
    }

    /// How many wrappers in `session_id` wait for their row.
    #[cfg(test)]
    pub(crate) fn unpaired_count(&self, session_id: SessionId) -> usize {
        self.lock()
            .get(&session_id)
            .map_or(0, |commands| commands.unpaired.len())
    }

    /// Pair a provisional command with the executor that accepted it. Only its
    /// provider can replace an ended attempt with an approved retry.
    pub fn attach_command_process(
        &self,
        start: &RunningCommandStart,
        process_id: String,
        accepts_input: bool,
    ) -> bool {
        let mut sessions = self.lock();
        let Some(commands) = sessions.get_mut(&start.session_id) else {
            return false;
        };
        let Some(index) = commands.index(&start.command_id) else {
            return false;
        };
        let row = &commands.rows[index];
        if row.shell.is_some() || !row.matches_start(start) {
            return false;
        }
        let mut row = commands.rows.remove(index);
        // First approval belongs to this Stop. Only a confirmed retry of an
        // ended process supersedes it.
        if row.start.process_id.is_some() {
            row.clear_stop();
        }
        row.start.process_id = Some(process_id);
        row.start.accepts_input = accepts_input;
        row.wrapper = RowWrapper::Waiting;
        row.facts = WrapperFacts::default();
        commands.pair_waiting_wrapper(&mut row);
        commands.rows.insert(index, row);
        commands.publish_commands();
        true
    }

    /// The wrapper that runs the original command; `None` before one pairs with its row
    /// and once it ended.
    #[cfg(any(test, feature = "test-support"))]
    pub fn paired_wrapper(&self, session_id: SessionId, command_id: &CommandId) -> Option<PartyId> {
        match self.lock().get(&session_id)?.row(command_id)?.wrapper {
            RowWrapper::Paired(party) => Some(party),
            RowWrapper::Waiting | RowWrapper::Ended => None,
        }
    }

    /// Notes `channel` as the one the process of `session_id` that runs `apart_run` alone, or for
    /// `None` its own, is followed on, so a stop of its wrappers reaches them.
    pub(crate) fn channel_followed(
        &self,
        session_id: SessionId,
        apart_run: Option<RunId>,
        channel: &Arc<CommandEndpoint>,
    ) {
        self.lock()
            .entry(session_id)
            .or_default()
            .channels
            .insert(apart_run, Arc::downgrade(channel));
    }

    /// The wrappers of `session_id` that wait for the provider to name their command, admitted
    /// after `after`.
    pub fn unpaired_wrappers_after(&self, session_id: SessionId, after: Timestamp) -> Vec<PartyId> {
        self.lock()
            .get(&session_id)
            .map_or_else(Vec::new, |commands| {
                commands
                    .unpaired
                    .iter()
                    .filter(|unpaired| unpaired.admitted_at > after)
                    .map(|unpaired| unpaired.party)
                    .collect()
            })
    }

    /// The wrapper that runs the original command and the channel it reaches the daemon
    /// on, that of the process that runs the command's run apart from the session's own where one
    /// does; `None` before a wrapper pairs with the command's row, once it ended, and while its
    /// channel is not followed.
    pub fn command_wrapper(
        &self,
        start: &RunningCommandStart,
    ) -> Option<(Arc<CommandEndpoint>, PartyId)> {
        let sessions = self.lock();
        let commands = sessions.get(&start.session_id)?;
        let row = commands
            .row(&start.command_id)
            .filter(|row| row.matches_start(start))?;
        let RowWrapper::Paired(party) = row.wrapper else {
            return None;
        };
        let channel = commands.run_channel(Some(row.start.run_id))?;
        Some((channel, party))
    }

    /// Stops the command the wrapper `party` of `session_id` runs, paired with its row or not,
    /// through its channel's `Stop` to it and to every party under it, and answers the parties it
    /// reached; none for a wrapper already let go. Fails with the channel's write or wait error.
    pub async fn stop_wrapper(
        &self,
        session_id: SessionId,
        party: PartyId,
    ) -> io::Result<StoppedCommandParties> {
        let channel = {
            let sessions = self.lock();
            sessions.get(&session_id).and_then(|commands| {
                match commands
                    .unpaired
                    .iter()
                    .find(|unpaired| unpaired.party == party)
                {
                    Some(unpaired) => commands.channels.get(&unpaired.apart_run)?.upgrade(),
                    None => commands
                        .rows
                        .iter()
                        .find(|row| row.wrapper == RowWrapper::Paired(party))
                        .and_then(|row| commands.run_channel(Some(row.start.run_id))),
                }
            })
        };
        let Some(channel) = channel else {
            return Ok(StoppedCommandParties::default());
        };
        match channel.prepare_stop(party).await? {
            Some(parties) => parties.stop(COMMAND_STOP_WAIT).await,
            None => Ok(StoppedCommandParties::default()),
        }
    }

    /// Forgets the wrapper `party`, whose command ended or whose process did, so a later process
    /// that reuses its id reaches no row of its.
    pub(crate) fn wrapper_ended(
        &self,
        session_id: SessionId,
        apart_run: Option<RunId>,
        party: PartyId,
    ) {
        let mut sessions = self.lock();
        if let Some(commands) = sessions.get_mut(&session_id) {
            commands
                .unpaired
                .retain(|unpaired| unpaired.party != party || unpaired.apart_run != apart_run);
            let mut changed = false;
            for row in &mut commands.rows {
                if row.wrapper == RowWrapper::Paired(party)
                    && is_channel_row(row, apart_run, &commands.apart_runs)
                {
                    row.wrapper = RowWrapper::Ended;
                    changed |= row.facts.prompt.take().is_some();
                    if let Some(waiting) = &mut row.facts.waiting {
                        changed |= waiting.is_waiting;
                        waiting.is_waiting = false;
                    }
                }
            }
            if changed {
                commands.publish_commands();
            }
        }
    }

    // Applies `change` to a wrapper's facts, on its row or while it waits for one; a change that
    // answers true sends the set.
    fn update_wrapper(
        &self,
        session_id: SessionId,
        party: PartyId,
        change: impl FnOnce(&mut WrapperFacts) -> bool,
    ) {
        let mut sessions = self.lock();
        let Some(commands) = sessions.get_mut(&session_id) else {
            return;
        };
        if let Some(row) = commands
            .rows
            .iter_mut()
            .find(|row| row.wrapper == RowWrapper::Paired(party))
        {
            if change(&mut row.facts) {
                commands.publish_commands();
            }
        } else if let Some(unpaired) = commands.unpaired_mut(party) {
            // An unidentifiable wrapper can never pair. Drop the prompt to answer empty.
            if !matches!(unpaired.command, WrapperCommand::ToolCall(None)) {
                change(&mut unpaired.facts);
            }
        }
    }
}
