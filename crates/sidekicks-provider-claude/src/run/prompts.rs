//! A live process speaks in physical uuids. Only a write on this session can
//! authorize an echo. Keep its queue identity through the turn opening and
//! through any interrupt receipt that follows a terminal command frame.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::methods::SessionReviewTarget;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::{RequestUnanswered, provider_failure_refusal};
use sidekicks_provider::driver::ports::{MessageDispatch, MessageReceipt};
use sidekicks_provider::driver::session_control::held_run_continue::ContinueDispatch;

use crate::DESCRIPTOR;
use crate::delivery::stream::ClaudeSessionStream;
use crate::run::routes::continuation::ClaudeContinuationOpening;
use crate::run::start::ClaudeRunStart;

/// An indeterminate frame or an interrupted batch still needs the provider's
/// record. Retain the underlying write error without asserting non-delivery.
pub(crate) fn unanswered_message(
    cause: impl std::error::Error + Send + Sync + 'static,
) -> DriverError {
    RequestUnanswered {
        refusal: provider_failure_refusal(
            &DESCRIPTOR.provider_id(),
            "Claude Code did not confirm delivery of the message",
            RefusalCode::ProviderUnavailable,
            None,
            cause,
        ),
    }
    .into()
}

impl ClaudeRunStart {
    /// Preserve the written prefix and any cut frame for their own receipts.
    /// An unsent suffix must not inherit the earlier messages' acceptance.
    pub(super) fn interrupted_batch(
        &self,
        session_id: SessionId,
        messages: &[MessageDispatch],
        uncertain: usize,
        cause: DriverError,
    ) -> DriverError {
        if uncertain == 0 {
            return cause;
        }
        if let Some(listener) = self.restarts.ports.message_taken.port() {
            for &message in &messages[uncertain..] {
                listener.message_receipt(session_id, message, MessageReceipt::Returned);
            }
        }
        unanswered_message(cause)
    }
}

/// A prompt taken once by the run it was written for or by its own later turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeTakenPrompt {
    /// The run that took the prompt.
    pub(crate) run_id: RunId,
    /// The queue item and the id carried by this frame, if it names a message.
    pub(crate) message: Option<MessageDispatch>,
}

/// Restore a provisional turn outside the prompt lock, on definite refusal only.
pub(crate) type ClaudeContinueRollback = Box<dyn FnOnce() + Send>;

struct ContinuedPrompt {
    stream: Weak<ClaudeSessionStream>,
    receipt: Box<dyn FnOnce(bool) + Send>,
    // An unnamed acceptance spends the undo but still needs the original
    // conversation file to confirm delivery to this session.
    rollback: Option<ClaudeContinueRollback>,
}

#[derive(Default)]
struct SessionPrompts {
    // None means this message opens its own turn. Removing it spends the only
    // receipt the write authorizes, even if later frames repeat its uuid.
    unreported: HashMap<String, Option<RunId>>,
    // A held answer has its own hand. Its physical uuid is never a queue item.
    continues: HashMap<String, ContinuedPrompt>,
    // Only a replacement write needs a different physical id.
    aliases: HashMap<String, QueueItemId>,
    // Since the most recent acceptance, oldest first, including commands.
    written: Vec<String>,
    // A standalone command holds the whole turn until it starts or is dropped.
    pending_command: Option<String>,
    // A priority write may start before earlier prompts. Fork restitution
    // must still include them in dispatch order.
    waiting: Vec<String>,
    // Non-steers awaiting a turn opening, oldest first.
    unopened: Vec<String>,
    daemon_openings: HashSet<String>,
    typed_commands: HashSet<String>,
    reviews: HashMap<String, SessionReviewTarget>,
    // A terminal command frame may precede the control reply for this turn.
    dropped: HashMap<String, QueueItemId>,
    previously_dropped: HashMap<String, QueueItemId>,
}

impl SessionPrompts {
    fn message(&self, uuid: &str) -> Option<MessageDispatch> {
        if self.continues.contains_key(uuid) {
            return None;
        }
        let provider_id = QueueItemId::new(uuid).ok()?;
        let item_id = self.aliases.get(uuid).copied().unwrap_or(provider_id);
        Some(MessageDispatch {
            item_id,
            provider_id,
        })
    }

    fn record(&mut self, uuid: &str, run_id: Option<RunId>) {
        if let Some(message) = self.message(uuid) {
            self.dropped.retain(|_, item| *item != message.item_id);
            self.previously_dropped
                .retain(|_, item| *item != message.item_id);
        }
        self.written.push(uuid.to_owned());
        self.waiting.push(uuid.to_owned());
        self.unreported.insert(uuid.to_owned(), run_id);
    }

    fn forget_alias_if_opened(&mut self, uuid: &str) {
        if !self.unreported.contains_key(uuid) && !self.unopened.iter().any(|id| id == uuid) {
            self.aliases.remove(uuid);
        }
    }
}

/// Every outstanding write is scoped to the live session that issued it.
#[derive(Default)]
pub(crate) struct ClaudeSentPrompts {
    sessions: HashMap<SessionId, SessionPrompts>,
}

impl ClaudeSentPrompts {
    /// A late user echo can confirm even a cut write. The receipt does not
    /// keep the pre-send guard alive while a line waits behind another.
    pub(crate) fn bind_continue(
        &mut self,
        stream: &Arc<ClaudeSessionStream>,
        uuid: &str,
        dispatch: Option<&ContinueDispatch>,
        opening: Option<Arc<ClaudeContinuationOpening>>,
        rollback: ClaudeContinueRollback,
    ) {
        let session_id = stream.session_id();
        let receipt = dispatch.map(ContinueDispatch::receipt);
        self.sessions
            .entry(session_id)
            .or_default()
            .continues
            .insert(
                uuid.to_owned(),
                ContinuedPrompt {
                    stream: Arc::downgrade(stream),
                    receipt: Box::new(move |taken| {
                        if let Some(receipt) = receipt {
                            receipt(taken);
                        } else if let Some(opening) = opening {
                            opening.settle_direct(taken);
                        }
                    }),
                    rollback: Some(rollback),
                },
            );
    }

    /// A later cancellation can stop a command already started. It cannot
    /// prove that this exact input was never taken.
    pub(crate) fn defer_unnamed_continue(&mut self, session_id: SessionId, uuid: &str) -> bool {
        let Some(prompt) = self
            .sessions
            .get_mut(&session_id)
            .and_then(|session| session.continues.get_mut(uuid))
        else {
            return false;
        };
        prompt.rollback = None;
        true
    }

    /// Exact input ids owned by this stream when its process exited.
    pub(crate) fn pending_continues(&self, stream: &Arc<ClaudeSessionStream>) -> Vec<String> {
        let Some(session) = self.sessions.get(&stream.session_id()) else {
            return Vec::new();
        };
        let owner = Arc::downgrade(stream);
        session
            .continues
            .iter()
            .filter(|(uuid, prompt)| {
                prompt.stream.ptr_eq(&owner) && session.unreported.contains_key(*uuid)
            })
            .map(|(uuid, _)| uuid.clone())
            .collect()
    }

    /// Take the undo together with this exact UUID's terminal drop.
    pub(crate) fn drop_input(
        &mut self,
        session_id: SessionId,
        uuid: &str,
    ) -> (Option<RunId>, Option<ClaudeContinueRollback>) {
        let rollback = if let Some(prompt) = self
            .sessions
            .get_mut(&session_id)
            .and_then(|session| session.continues.get_mut(uuid))
        {
            let Some(undo) = prompt.rollback.take() else {
                // Started or echoed first. Keep the id for the exit read.
                return (None, None);
            };
            Some(undo)
        } else {
            None
        };
        (self.record_dropped(session_id, uuid), rollback)
    }

    /// Bind a replacement write before registering its prompt. The provider
    /// keeps the physical id for conversation cuts and cancellation.
    pub(crate) fn bind_dispatch(&mut self, session_id: SessionId, message: MessageDispatch) {
        if message.provider_id != message.item_id {
            self.sessions
                .entry(session_id)
                .or_default()
                .aliases
                .insert(message.provider_id.to_string(), message.item_id);
        }
    }

    /// The logical item named by a physical opening or command member.
    pub(crate) fn item_id(&self, session_id: SessionId, uuid: &str) -> Option<QueueItemId> {
        self.sessions
            .get(&session_id)?
            .message(uuid)
            .map(|message| message.item_id)
    }

    /// Only an outstanding human write can authorize a command's parentless helper.
    pub(crate) fn mark_typed_command(&mut self, session_id: SessionId, uuid: &str) {
        if let Some(session) = self.sessions.get_mut(&session_id)
            && session.unreported.contains_key(uuid)
        {
            session.typed_commands.insert(uuid.to_owned());
        }
    }

    /// Only the native start spends a command's launch, even if its receipt arrived first.
    pub(crate) fn take_typed_command(&mut self, session_id: SessionId, uuid: &str) -> bool {
        self.sessions
            .get_mut(&session_id)
            .is_some_and(|session| session.typed_commands.remove(uuid))
    }

    /// Records the message before the provider can echo it.
    pub(crate) fn record_written(
        &mut self,
        session_id: SessionId,
        run_id: RunId,
        message_uuid: &str,
        is_steer: bool,
    ) {
        let session = self.sessions.entry(session_id).or_default();
        session.record(message_uuid, Some(run_id));
        if !is_steer {
            session.unopened.push(message_uuid.to_owned());
        }
    }

    /// A message sent for the next turn keeps no current run going.
    pub(crate) fn record_written_for_next_turn(
        &mut self,
        session_id: SessionId,
        message_uuid: &str,
    ) {
        self.sessions
            .entry(session_id)
            .or_default()
            .record(message_uuid, None);
    }

    /// A review opens its own turn only when the process starts this command.
    pub(crate) fn record_review_for_next_turn(
        &mut self,
        session_id: SessionId,
        message_uuid: &str,
        target: SessionReviewTarget,
    ) {
        self.record_written_for_next_turn(session_id, message_uuid);
        self.record_review_opening(session_id, message_uuid, target);
    }

    /// A preceding job or queued message must not open at a later review.
    pub(crate) fn note_review_turn_start(&mut self, session_id: SessionId, message_uuid: &str) {
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        if session.reviews.contains_key(message_uuid)
            && matches!(session.unreported.get(message_uuid), Some(None))
            && !session.unopened.iter().any(|uuid| uuid == message_uuid)
        {
            session.unopened.push(message_uuid.to_owned());
        }
    }

    /// Remember the review's exact opening and target until the command starts.
    pub(crate) fn record_review_opening(
        &mut self,
        session_id: SessionId,
        message_uuid: &str,
        target: SessionReviewTarget,
    ) {
        let session = self.sessions.entry(session_id).or_default();
        session.daemon_openings.insert(message_uuid.to_owned());
        session.reviews.insert(message_uuid.to_owned(), target);
    }

    /// The target of the review starting on this session, once.
    pub(crate) fn take_started_review(
        &mut self,
        session_id: SessionId,
        message_uuid: &str,
    ) -> Option<SessionReviewTarget> {
        self.sessions
            .get_mut(&session_id)?
            .reviews
            .remove(message_uuid)
    }

    /// Whether this session wrote the prompt for a new turn of its own.
    pub(crate) fn opens_turn_of_its_own(&self, session_id: SessionId, uuid: &str) -> bool {
        self.sessions
            .get(&session_id)
            .is_some_and(|session| matches!(session.unreported.get(uuid), Some(None)))
    }

    /// A standalone command can be the newest write for a conversation cut.
    pub(crate) fn record_written_command(&mut self, session_id: SessionId, command_uuid: &str) {
        let session = self.sessions.entry(session_id).or_default();
        session.pending_command = Some(command_uuid.to_owned());
        session.written.push(command_uuid.to_owned());
    }

    /// An opening made by the daemon carries none of the person's words.
    pub(crate) fn record_daemon_opening(&mut self, session_id: SessionId, message_uuid: &str) {
        self.sessions
            .entry(session_id)
            .or_default()
            .daemon_openings
            .insert(message_uuid.to_owned());
    }

    /// Whether this exact opening is the daemon's, once.
    pub(crate) fn take_daemon_opening(&mut self, session_id: SessionId, uuid: &str) -> bool {
        self.sessions
            .get_mut(&session_id)
            .is_some_and(|session| session.daemon_openings.remove(uuid))
    }

    /// A next-turn message waits for a lead. Unclaimed job and replay ids
    /// create no receipt or stored state, even on a long-running process.
    pub(crate) fn record_taken(
        &mut self,
        session_id: SessionId,
        uuid: &str,
        lead_run: Option<RunId>,
    ) -> Option<ClaudeTakenPrompt> {
        let session = self.sessions.get_mut(&session_id)?;
        if session.pending_command.as_deref() == Some(uuid) {
            session.pending_command = None;
            if let Some(at) = session.written.iter().position(|id| id == uuid) {
                session.written.drain(..at);
            }
            return None;
        }
        let run_id = (*session.unreported.get(uuid)?).or(lead_run)?;
        let message = session.message(uuid);
        if let Some(receipt) = session.continues.remove(uuid) {
            (receipt.receipt)(true);
        }
        session.unreported.remove(uuid);
        session.waiting.retain(|id| id != uuid);
        session.forget_alias_if_opened(uuid);
        if let Some(taken_at) = session.written.iter().position(|written| written == uuid) {
            session.written.drain(..taken_at);
        }
        Some(ClaudeTakenPrompt { run_id, message })
    }

    /// Only this session's outstanding write can report a terminal drop.
    pub(crate) fn pending_message(
        &self,
        session_id: SessionId,
        uuid: &str,
    ) -> Option<MessageDispatch> {
        let session = self.sessions.get(&session_id)?;
        session.unreported.get(uuid)?;
        session.message(uuid)
    }

    /// Drop only an untaken prompt. A command ending cancelled after its
    /// message was taken does not remove the message from the conversation.
    pub(crate) fn record_dropped(&mut self, session_id: SessionId, uuid: &str) -> Option<RunId> {
        let session = self.sessions.get_mut(&session_id)?;
        if session.pending_command.as_deref() == Some(uuid) {
            session.pending_command = None;
            session.written.retain(|id| id != uuid);
            return None;
        }
        let prompt = session.unreported.remove(uuid);
        session.typed_commands.remove(uuid);
        if prompt.is_some() {
            if let Some(message) = session.message(uuid) {
                session.dropped.insert(uuid.to_owned(), message.item_id);
            }
            if let Some(receipt) = session.continues.remove(uuid) {
                (receipt.receipt)(false);
            }
            session.written.retain(|written| written != uuid);
            session.waiting.retain(|id| id != uuid);
            session.unopened.retain(|opening| opening != uuid);
        }
        if prompt.is_some() || session.reviews.contains_key(uuid) {
            session.daemon_openings.remove(uuid);
            session.reviews.remove(uuid);
        }
        session.forget_alias_if_opened(uuid);
        prompt.flatten()
    }

    /// Translate an interrupt receipt even if the command drop arrived first.
    /// A replacement write retires the old cancellation before it can be reused.
    pub(crate) fn take_canceled(
        &mut self,
        session_id: SessionId,
        uuid: &str,
    ) -> Option<QueueItemId> {
        let session = self.sessions.get_mut(&session_id)?;
        session
            .dropped
            .remove(uuid)
            .or_else(|| session.previously_dropped.remove(uuid))
    }

    /// The provider sends a terminal command frame through the following turn.
    pub(crate) fn note_turn_end(&mut self, session_id: SessionId) {
        if let Some(session) = self.sessions.get_mut(&session_id) {
            // An echo or transcript record can precede the command's own start.
            session
                .typed_commands
                .retain(|uuid| session.unreported.contains_key(uuid));
            session.previously_dropped = std::mem::take(&mut session.dropped);
        }
    }

    /// Skip reading transcript bodies when there is no input left to confirm.
    pub(crate) fn has_unreported_prompts(&self, session_id: SessionId) -> bool {
        self.sessions
            .get(&session_id)
            .is_some_and(|session| !session.unreported.is_empty())
    }

    /// A recorded prompt confirms its own run's input. Only native turn evidence
    /// can assign a message waiting for its next run.
    pub(crate) fn awaits_recording(&self, session_id: SessionId, uuid: &str) -> bool {
        self.sessions
            .get(&session_id)
            .is_some_and(|session| matches!(session.unreported.get(uuid), Some(Some(_))))
    }

    /// Whether this run still has a message waiting in its process.
    pub(crate) fn has_untaken_message(&self, run_id: RunId) -> bool {
        self.sessions.values().any(|session| {
            session
                .unreported
                .values()
                .any(|owner| *owner == Some(run_id))
        })
    }

    /// Physical ids a conversation cut can still remove. A cut by itself
    /// cannot say the provider took a held answer.
    pub(crate) fn untaken_for(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> impl Iterator<Item = &str> {
        self.sessions
            .get(&session_id)
            .into_iter()
            .flat_map(|session| {
                session
                    .unreported
                    .iter()
                    .filter(move |(uuid, _)| !session.continues.contains_key(*uuid))
            })
            .filter(move |(_, owner)| **owner == Some(run_id))
            .map(|(uuid, _)| uuid.as_str())
    }

    /// Queue items to return when a fork replaces this process.
    pub(crate) fn untaken_for_session(&self, session_id: SessionId) -> Vec<String> {
        let Some(session) = self.sessions.get(&session_id) else {
            return Vec::new();
        };
        session
            .waiting
            .iter()
            .filter_map(|uuid| session.message(uuid))
            .map(|message| message.item_id.to_string())
            .collect()
    }

    /// The oldest non-steer opens this turn. Its provider id remains the turn
    /// id, while its queue item identifies the transcript and cut group.
    pub(crate) fn take_turn_opening(
        &mut self,
        session_id: SessionId,
    ) -> Option<(String, Option<QueueItemId>)> {
        let session = self.sessions.get_mut(&session_id)?;
        let mut openings = std::mem::take(&mut session.unopened).into_iter();
        let uuid = openings.next()?;
        let item = if session.daemon_openings.contains(&uuid) {
            QueueItemId::new(&uuid).ok()
        } else {
            session.message(&uuid).map(|message| message.item_id)
        };
        session.forget_alias_if_opened(&uuid);
        for member in openings {
            session.forget_alias_if_opened(&member);
        }
        Some((uuid, item))
    }

    /// Whether this process wrote the command that is starting.
    pub(crate) fn was_written(&self, session_id: SessionId, uuid: &str) -> bool {
        self.sessions.get(&session_id).is_some_and(|session| {
            session.unreported.contains_key(uuid) || session.written.iter().any(|id| id == uuid)
        })
    }

    /// The newest physical id sent to the process.
    pub(crate) fn newest_for(&self, session_id: SessionId) -> Option<&str> {
        self.sessions
            .get(&session_id)?
            .written
            .last()
            .map(String::as_str)
    }

    /// The conversation file decides what a process took after it is gone.
    pub(crate) fn forget_session(&mut self, session_id: SessionId) {
        self.sessions.remove(&session_id);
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
                message: None,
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
            prompts
                .take_turn_opening(session_id)
                .map(|(id, _)| id)
                .as_deref(),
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
            prompts
                .take_turn_opening(session_id)
                .map(|(id, _)| id)
                .as_deref(),
            Some("review")
        );
        assert!(prompts.take_daemon_opening(session_id, "review"));
        assert_eq!(
            prompts.take_started_review(session_id, "review"),
            Some(SessionReviewTarget::Branch)
        );
        assert_eq!(prompts.take_started_review(session_id, "review"), None);
        assert_eq!(prompts.take_started_review(session_id, "dropped"), None);
    }
}
