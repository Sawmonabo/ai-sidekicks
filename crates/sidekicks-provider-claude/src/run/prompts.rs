//! The messages the daemon wrote to each Claude Code session's live process and has not yet
//! reported taken, the newest one per session and those that wait to open its next turn: a
//! conversation cut names the newest as the last one Claude Code saw.
//! The earliest signal that Claude Code took a message reports it once, under the run it was
//! written for and saying whether this process wrote it; a message not yet taken keeps its run
//! going into Claude Code's next turn. A message written for the session's next turn belongs to no
//! run until that turn starts with it, and is reported under the run that takes that turn. A
//! review written for the next turn opens that turn as the daemon's own opening, and is known by
//! its target until the turn starts with it or Claude Code drops it.

use std::collections::{HashMap, HashSet};

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::methods::SessionReviewTarget;
use sidekicks_contracts::session::id::SessionId;

// A message written to the live process and not yet reported taken, for its run, or for the
// session's next turn when `None`.
struct UnreportedPrompt {
    session_id: SessionId,
    run_id: Option<RunId>,
}

// One session's messages its process settled, taken or dropped, by the turn whose `result` came
// after: Claude Code ends a message's command after that `result`, so a message stays settled
// through the turn after its own and is forgotten at that turn's `result`.
#[derive(Default)]
struct SettledMessages {
    since_last_turn_end: HashSet<String>,
    before_last_turn_end: HashSet<String>,
}

/// A message Claude Code took, reported once: the run to report it under, and whether this process
/// recorded it at a write, which a message kept from before a restart was not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeTakenPrompt {
    /// The run it was written for, or the lead run for a message never recorded.
    pub(crate) run_id: RunId,
    /// Whether this process recorded it at a write.
    pub(crate) is_written: bool,
}

/// Every message written to a live Claude Code process and not yet reported taken, by the uuid
/// its user frame carried, with the uuids each session's process already settled.
#[derive(Default)]
pub(crate) struct ClaudeSentPrompts {
    unreported: HashMap<String, UnreportedPrompt>,
    // Reported or dropped, so a later signal for one reports nothing.
    settled_by_session: HashMap<SessionId, SettledMessages>,
    // Each session's messages, oldest first, from the newest one taken to the newest written, so
    // the one before a dropped newest is still known.
    written_by_session: HashMap<SessionId, Vec<String>>,
    // Each session's messages that are no steer written since its last turn opened, oldest first:
    // a steer lands in the turn running, and Claude Code takes every message waiting into its next
    // turn, so the oldest of them opens it, as the first of a start's messages does on Codex.
    unopened_by_session: HashMap<SessionId, Vec<String>>,
    // Each session's openings written for a turn the daemon made, a review, which carries none of
    // the person's words, until that turn opens.
    daemon_openings_by_session: HashMap<SessionId, HashSet<String>>,
    // The reviews written for a turn of their own that has not started yet, by uuid, with the
    // session and what each covers.
    next_turn_reviews: HashMap<String, (SessionId, SessionReviewTarget)>,
}

impl ClaudeSentPrompts {
    /// Records a message written to the session's process for `run_id` (a start, a steer, a
    /// resume's kept message or an override sentence) as its newest, not yet reported taken.
    pub(crate) fn record_written(
        &mut self,
        session_id: SessionId,
        run_id: RunId,
        message_uuid: &str,
        is_steer: bool,
    ) {
        self.written_by_session
            .entry(session_id)
            .or_default()
            .push(message_uuid.to_owned());
        if !is_steer {
            self.unopened_by_session
                .entry(session_id)
                .or_default()
                .push(message_uuid.to_owned());
        }
        self.unreported.insert(
            message_uuid.to_owned(),
            UnreportedPrompt {
                session_id,
                run_id: Some(run_id),
            },
        );
    }

    /// Records a message written to the session's process for its next turn, which no running
    /// turn takes, as its newest, not yet reported taken: it keeps no run going, and the turn it
    /// starts is one of Claude Code's, whose run it is reported under.
    pub(crate) fn record_written_for_next_turn(
        &mut self,
        session_id: SessionId,
        message_uuid: &str,
    ) {
        self.written_by_session
            .entry(session_id)
            .or_default()
            .push(message_uuid.to_owned());
        self.unreported.insert(
            message_uuid.to_owned(),
            UnreportedPrompt {
                session_id,
                run_id: None,
            },
        );
    }

    /// Records a review of `target` written to the session's process for its next turn, as
    /// [`ClaudeSentPrompts::record_written_for_next_turn`] records a message, except that the turn
    /// it starts opens at it, as the daemon's own opening, once that turn starts.
    pub(crate) fn record_review_for_next_turn(
        &mut self,
        session_id: SessionId,
        message_uuid: &str,
        target: SessionReviewTarget,
    ) {
        self.record_written_for_next_turn(session_id, message_uuid);
        self.record_review_opening(session_id, message_uuid, target);
    }

    /// Claude Code started `message_uuid`: where it is a review written for the next turn, the
    /// turn starting now opens at it. Read at its `started` rather than at the write, since a turn
    /// Claude Code starts ahead of it, with a message queued before it, must not open at it.
    pub(crate) fn note_review_turn_start(&mut self, session_id: SessionId, message_uuid: &str) {
        if !self.next_turn_reviews.contains_key(message_uuid)
            || !self.opens_turn_of_its_own(message_uuid)
        {
            return;
        }
        let unopened = self.unopened_by_session.entry(session_id).or_default();
        if !unopened.iter().any(|uuid| uuid == message_uuid) {
            unopened.push(message_uuid.to_owned());
        }
    }

    /// Records that `message_uuid`, about to be written to the session's process, is a review of
    /// `target` that opens a turn of its own: the daemon's opening, whose start begins the review.
    pub(crate) fn record_review_opening(
        &mut self,
        session_id: SessionId,
        message_uuid: &str,
        target: SessionReviewTarget,
    ) {
        self.record_daemon_opening(session_id, message_uuid);
        self.next_turn_reviews
            .insert(message_uuid.to_owned(), (session_id, target));
    }

    /// What the review `message_uuid` covers, once Claude Code starts its turn; it is forgotten
    /// here, and `None` for any other message.
    pub(crate) fn take_started_review(
        &mut self,
        message_uuid: &str,
    ) -> Option<SessionReviewTarget> {
        self.next_turn_reviews
            .remove(message_uuid)
            .map(|(_session_id, target)| target)
    }

    /// Whether `message_uuid` was written for the session's next turn and not yet taken, so the
    /// turn it starts is one Claude Code starts, for a run of its own.
    pub(crate) fn opens_turn_of_its_own(&self, message_uuid: &str) -> bool {
        self.unreported
            .get(message_uuid)
            .is_some_and(|prompt| prompt.run_id.is_none())
    }

    /// Records a command the session's own process runs as a turn of its own, such as its
    /// `/compact`, as its newest message: Claude Code counts it among the messages a cut must name
    /// as seen, and it is written for no run.
    pub(crate) fn record_written_command(&mut self, session_id: SessionId, command_uuid: &str) {
        self.written_by_session
            .entry(session_id)
            .or_default()
            .push(command_uuid.to_owned());
    }

    /// Records that `message_uuid`, an opening the session's process was written, opens a turn the
    /// daemon made, a review, which carries none of the person's words.
    pub(crate) fn record_daemon_opening(&mut self, session_id: SessionId, message_uuid: &str) {
        self.daemon_openings_by_session
            .entry(session_id)
            .or_default()
            .insert(message_uuid.to_owned());
    }

    /// Whether `message_uuid`, the opening of the session's turn starting now, opens a turn the
    /// daemon made; it is forgotten either way.
    pub(crate) fn take_daemon_opening(
        &mut self,
        session_id: SessionId,
        message_uuid: &str,
    ) -> bool {
        self.daemon_openings_by_session
            .get_mut(&session_id)
            .is_some_and(|openings| openings.remove(message_uuid))
    }

    /// Claude Code took `message_uuid` (its `started` state, a turn's `user_message_uuids` or its
    /// replayed echo): answers the run to report it under, the run recorded at the write or, for a
    /// message written for the next turn or one this process never recorded, `lead_run`, with
    /// whether it was recorded; `None` once the message is settled, and for a message written for
    /// the next turn while no run holds the turn, which waits for the turn's next signal.
    pub(crate) fn record_taken(
        &mut self,
        session_id: SessionId,
        message_uuid: &str,
        lead_run: Option<RunId>,
    ) -> Option<ClaudeTakenPrompt> {
        if lead_run.is_none() && self.opens_turn_of_its_own(message_uuid) {
            return None;
        }
        if !self.settle(session_id, message_uuid) {
            return None;
        }
        // A taken message is never dropped, so none written before it can be newest again.
        if let Some(written) = self.written_by_session.get_mut(&session_id)
            && let Some(taken_at) = written.iter().position(|uuid| uuid == message_uuid)
        {
            written.drain(..taken_at);
        }
        match self.unreported.remove(message_uuid) {
            Some(prompt) => Some(ClaudeTakenPrompt {
                run_id: prompt.run_id.or(lead_run)?,
                is_written: true,
            }),
            None => lead_run.map(|run_id| ClaudeTakenPrompt {
                run_id,
                is_written: false,
            }),
        }
    }

    /// Claude Code dropped `message_uuid` before taking it (`discarded`, `refused`, `cancelled`,
    /// an interrupt receipt's `cancelled` list), or it was taken back or never left: it is settled
    /// with no report, answering the run it was written for, if any. A message Claude Code already
    /// took stays in its conversation when its command ends `cancelled`, so it is kept as written.
    pub(crate) fn record_dropped(
        &mut self,
        session_id: SessionId,
        message_uuid: &str,
    ) -> Option<RunId> {
        self.settle_untaken(session_id, message_uuid)
            .and_then(|prompt| prompt.run_id)
    }

    /// The session's turn ended, its `result` read, whether a run led it or none did: the messages
    /// settled before the turn before it are forgotten, since Claude Code sends nothing more of
    /// them, so a long-lived process keeps the messages of two turns at most.
    pub(crate) fn note_turn_end(&mut self, session_id: SessionId) {
        if let Some(settled) = self.settled_by_session.get_mut(&session_id) {
            settled.before_last_turn_end = std::mem::take(&mut settled.since_last_turn_end);
        }
    }

    // Settles a message Claude Code never took, so no later signal reports it, no turn opens on it
    // and it is never named newest; answers what was recorded at its write.
    fn settle_untaken(
        &mut self,
        session_id: SessionId,
        message_uuid: &str,
    ) -> Option<UnreportedPrompt> {
        // A message settled already was taken, a drop having left the list before, and a taken
        // message stays in Claude Code's conversation, so it can still be newest.
        let is_settled = !self.settle(session_id, message_uuid);
        if !is_settled && let Some(written) = self.written_by_session.get_mut(&session_id) {
            written.retain(|uuid| uuid != message_uuid);
        }
        if let Some(unopened) = self.unopened_by_session.get_mut(&session_id) {
            unopened.retain(|uuid| uuid != message_uuid);
        }
        if let Some(openings) = self.daemon_openings_by_session.get_mut(&session_id) {
            openings.remove(message_uuid);
        }
        self.next_turn_reviews.remove(message_uuid);
        self.unreported.remove(message_uuid)
    }

    /// Whether a message written for `run_id`, a steer into its turn or one that opens its next,
    /// waits in Claude Code's input, not yet taken: Claude Code starts its next turn with it.
    pub(crate) fn has_untaken_message(&self, run_id: RunId) -> bool {
        self.unreported
            .values()
            .any(|prompt| prompt.run_id == Some(run_id))
    }

    /// The uuids of the messages written to the session's process for `run_id`, steers included,
    /// that Claude Code has not yet reported taken.
    pub(crate) fn untaken_for(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> impl Iterator<Item = &str> {
        self.unreported
            .iter()
            .filter(move |(_uuid, prompt)| {
                prompt.session_id == session_id && prompt.run_id == Some(run_id)
            })
            .map(|(uuid, _prompt)| uuid.as_str())
    }

    /// The uuids of the messages written to the session's process that Claude Code has not yet
    /// reported taken, oldest first.
    pub(crate) fn untaken_for_session(&self, session_id: SessionId) -> Vec<String> {
        self.written_by_session
            .get(&session_id)
            .into_iter()
            .flatten()
            .filter(|uuid| self.unreported.contains_key(uuid.as_str()))
            .cloned()
            .collect()
    }

    /// The message that opens the session's turn starting now, its user message's uuid: the
    /// oldest message sent to its process since its last turn opened that is no steer; `None` for
    /// a turn Claude Code started itself. The rest are forgotten here: those Claude Code took into
    /// the same command are reported taken in the turn as its members.
    pub(crate) fn take_turn_opening(&mut self, session_id: SessionId) -> Option<String> {
        self.unopened_by_session
            .remove(&session_id)?
            .into_iter()
            .next()
    }

    /// Whether the daemon wrote `message_uuid` to the session's process, as far as Claude Code can
    /// still start it: a message not yet reported taken, or one written since the newest taken, a
    /// command the process runs as its own turn among them.
    pub(crate) fn was_written(&self, session_id: SessionId, message_uuid: &str) -> bool {
        self.unreported.contains_key(message_uuid)
            || self
                .written_by_session
                .get(&session_id)
                .is_some_and(|written| written.iter().any(|uuid| uuid == message_uuid))
    }

    /// The newest message sent to the session's process, if one is known.
    pub(crate) fn newest_for(&self, session_id: SessionId) -> Option<&str> {
        self.written_by_session
            .get(&session_id)
            .and_then(|written| written.last())
            .map(String::as_str)
    }

    /// Forgets the session's messages, its process gone; the session's conversation file decides
    /// which of them were taken.
    pub(crate) fn forget_session(&mut self, session_id: SessionId) {
        self.written_by_session.remove(&session_id);
        self.unopened_by_session.remove(&session_id);
        self.daemon_openings_by_session.remove(&session_id);
        self.settled_by_session.remove(&session_id);
        self.unreported
            .retain(|_uuid, prompt| prompt.session_id != session_id);
        self.next_turn_reviews
            .retain(|_uuid, (review_session_id, _target)| *review_session_id != session_id);
    }

    // Settles `message_uuid` on the session, answering `false` where it was settled already.
    fn settle(&mut self, session_id: SessionId, message_uuid: &str) -> bool {
        let settled = self.settled_by_session.entry(session_id).or_default();
        !settled.before_last_turn_end.contains(message_uuid)
            && settled.since_last_turn_end.insert(message_uuid.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::session::controls::methods::SessionReviewTarget;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;

    use super::{ClaudeSentPrompts, ClaudeTakenPrompt};

    fn run() -> RunId {
        RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id")
    }

    fn session() -> SessionId {
        SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id")
    }

    // Kills: reporting a second signal for one message, reporting under the lead run instead of
    // the run recorded at the write, and keeping a taken steer as untaken.
    #[test]
    fn the_first_signal_reports_once_under_the_written_run() {
        let session_id = session();
        let (steered_run, lead_run) = (run(), run());
        let mut prompts = ClaudeSentPrompts::default();
        prompts.record_written(session_id, steered_run, "steer", true);
        assert!(prompts.has_untaken_message(steered_run));

        assert_eq!(
            prompts.record_taken(session_id, "steer", Some(lead_run)),
            Some(ClaudeTakenPrompt {
                run_id: steered_run,
                is_written: true,
            })
        );
        assert!(!prompts.has_untaken_message(steered_run));
        assert_eq!(
            prompts.record_taken(session_id, "steer", Some(lead_run)),
            None
        );
    }

    // Kills: a dropped message left waiting to open the next turn, which keys that turn on a
    // message Claude Code never took.
    #[test]
    fn a_dropped_message_opens_no_turn() {
        let session_id = session();
        let run_id = run();
        let mut prompts = ClaudeSentPrompts::default();
        prompts.record_written(session_id, run_id, "dropped", false);
        prompts.record_dropped(session_id, "dropped");
        prompts.record_written(session_id, run_id, "real", false);

        assert_eq!(
            prompts.take_turn_opening(session_id).as_deref(),
            Some("real")
        );
    }

    // Kills: a review written for the next turn opening a turn Claude Code starts ahead of it, or
    // landing as the person's words instead of opening its own, its start not beginning the review
    // or beginning it twice, and a review Claude Code dropped, by a withdraw or an interrupt that
    // cancels what waits, begun anyway.
    #[test]
    fn a_review_for_the_next_turn_opens_its_own_turn_and_begins_once_unless_dropped() {
        let session_id = session();
        let mut prompts = ClaudeSentPrompts::default();
        prompts.record_written_for_next_turn(session_id, "message");
        prompts.record_review_for_next_turn(session_id, "dropped", SessionReviewTarget::Branch);
        prompts.record_review_for_next_turn(session_id, "review", SessionReviewTarget::Branch);
        prompts.record_dropped(session_id, "dropped");

        prompts.note_review_turn_start(session_id, "message");
        assert_eq!(prompts.take_turn_opening(session_id), None);
        prompts.note_review_turn_start(session_id, "dropped");
        prompts.note_review_turn_start(session_id, "review");
        assert_eq!(
            prompts.take_turn_opening(session_id).as_deref(),
            Some("review")
        );
        assert!(prompts.take_daemon_opening(session_id, "review"));
        assert_eq!(
            prompts.take_started_review("review"),
            Some(SessionReviewTarget::Branch)
        );
        assert_eq!(prompts.take_started_review("review"), None);
        assert_eq!(prompts.take_started_review("dropped"), None);
    }
}
