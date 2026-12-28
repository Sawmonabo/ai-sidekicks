//! Codex names the handed message on its echo. Only one that opened a run owns its reply.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageKind, SessionMessageSender,
};
use sidekicks_provider::port::session_message_reading_publisher::{
    SessionMessageArrival, SessionMessageReading, SessionMessageReadingPublisher,
};
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;

use super::CodexHeldMessage;
use crate::messages::{CODEX_TURN_FAILED_UNNAMED_NOTICE, compose_codex_wake_up_text};
use crate::session::state::CodexSessionRecord;

/// The daemon's messages until their echoes and the replies to the turns they opened.
pub(crate) struct CodexPeerMessages {
    sent: Mutex<HashMap<(SessionId, QueueItemId), HandedMessage>>,
    turns: Mutex<HashMap<(SessionId, RunId), Reply>>,
    readings: Arc<PortRegistration<Arc<dyn SessionMessageReadingPublisher>>>,
}

struct HandedMessage {
    run_id: RunId,
    message: CodexHeldMessage,
    hand: Hand,
}

// A pause can return a steer before its RPC answers. A lost answer leaves
// delivery to the exact echo or the original conversation's receipt.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hand {
    Opening,
    Steering,
    Acknowledged,
    Returned,
}

struct Reply {
    message_id: String,
    answer: Option<String>,
}

impl CodexPeerMessages {
    /// Publishes on the same port as the session's refusals and give-backs.
    pub(crate) fn new(
        readings: Arc<PortRegistration<Arc<dyn SessionMessageReadingPublisher>>>,
    ) -> Self {
        Self {
            sent: Mutex::default(),
            turns: Mutex::default(),
            readings,
        }
    }

    /// Starts tracking before the write, since Codex may echo before answering it.
    pub(super) fn track(
        &self,
        session_id: SessionId,
        run_id: RunId,
        message: Arc<SessionMessageDelivery>,
        opens_turn: bool,
    ) {
        lock(&self.sent).insert(
            (session_id, message.message_id),
            HandedMessage {
                run_id,
                message: CodexHeldMessage::new(message),
                hand: if opens_turn {
                    Hand::Opening
                } else {
                    Hand::Steering
                },
            },
        );
    }

    /// A pause or model retry may give back only a steer the RPC acknowledged.
    pub(crate) fn return_steer(&self, session: SessionId, id: QueueItemId) -> bool {
        let mut sent = lock(&self.sent);
        let Some(message) = sent.get_mut(&(session, id)) else {
            return false;
        };
        if message.hand != Hand::Acknowledged {
            message.hand = Hand::Returned;
            return true;
        }
        sent.remove(&(session, id));
        drop(sent);
        self.publish(SessionMessageReading::GivenBack {
            message_id: id.to_string(),
        });
        true
    }

    /// Finish a deferred give-back only after a successful steer.
    pub(super) fn acknowledged(&self, session: SessionId, id: QueueItemId) {
        let mut sent = lock(&self.sent);
        let Some(message) = sent.get_mut(&(session, id)) else {
            return;
        };
        let returned = message.hand == Hand::Returned;
        message.hand = Hand::Acknowledged;
        drop(sent);
        if returned {
            self.return_steer(session, id);
        }
    }

    /// Takes a definitive refusal out of the messages awaiting an echo.
    pub(crate) fn settle(&self, session_id: SessionId, message_id: QueueItemId) -> bool {
        lock(&self.sent).remove(&(session_id, message_id)).is_some()
    }

    /// Publishes an arrival for a message of the daemon's own. Other echoes belong to the queue.
    pub(crate) fn take_echo(
        &self,
        record: &CodexSessionRecord,
        turn_id: &str,
        message_id: QueueItemId,
    ) -> bool {
        let session_id = record.session_id;
        let Some(HandedMessage {
            run_id,
            message,
            hand,
        }) = lock(&self.sent).remove(&(session_id, message_id))
        else {
            return false;
        };
        let CodexHeldMessage::Delivery(message) = message else {
            self.publish(SessionMessageReading::Delivered {
                message_id: message_id.to_string(),
                turn_record: None,
            });
            return true;
        };
        let opens_turn = hand == Hand::Opening;
        let peer_turn_number = record
            .delivery
            .turn_opening_by_turn_id
            .get(turn_id)
            .filter(|opening| {
                opens_turn
                    && matches!(&message.sender, SessionMessageSender::Session(_))
                    && matches!(&message.kind, SessionMessageKind::Message { .. })
                    && opening.opening == Some(message_id)
                    && opening.later.is_empty()
                    && record.active_turn_run(turn_id) == Some(run_id)
            })
            .and_then(|_| record.delivery.started_turn_by_turn_id.get(turn_id))
            .map(|started| started.turn_number);
        let message_id = message_id.to_string();
        let sender = message.sender.session_id();
        let (body, hop_chain) = match &message.kind {
            SessionMessageKind::Message {
                body, hop_chain, ..
            } => {
                if opens_turn && sender.is_some() {
                    lock(&self.turns).insert(
                        (session_id, run_id),
                        Reply {
                            message_id: message_id.clone(),
                            answer: None,
                        },
                    );
                }
                (body.clone(), hop_chain.clone())
            }
            SessionMessageKind::Answer { body } => (body.clone(), Vec::new()),
            SessionMessageKind::WakeUp(end) => (
                compose_codex_wake_up_text(
                    &message.sender_name,
                    sender.expect("a wait names its session"),
                    end,
                ),
                Vec::new(),
            ),
            SessionMessageKind::Webhook(_)
            | SessionMessageKind::RequestUpdate { .. }
            | SessionMessageKind::Reminder { .. }
            | SessionMessageKind::TaskResult { .. } => {
                self.publish(SessionMessageReading::Delivered {
                    message_id,
                    turn_record: None,
                });
                return true;
            }
        };
        let (from, sender_message_id) = match &message.sender {
            SessionMessageSender::Session(_)
            | SessionMessageSender::Person(_)
            | SessionMessageSender::Event(_) => (&message.sender_name, &message_id),
            SessionMessageSender::External {
                address,
                message_id,
            } => (address, message_id),
        };
        self.publish(SessionMessageReading::Arrived(SessionMessageArrival {
            session_id,
            run_id: Some(run_id),
            sender_message_id: Some(sender_message_id.clone()),
            message_id,
            from: from.clone(),
            from_session: sender.map(|id| id.to_string()),
            from_name: Some(message.sender_name.clone()),
            hop_chain,
            sender_process_id: None,
            attachments: message.attachments.clone(),
            body: Some(body),
            is_turn_start: opens_turn,
            peer_turn_number,
        }));
        true
    }

    /// Keeps the final reply for an opening message, excluding commentary and child threads.
    pub(crate) fn note_reply(&self, session_id: SessionId, run_id: RunId, text: &str) {
        if let Some(reply) = lock(&self.turns).get_mut(&(session_id, run_id)) {
            reply.answer = Some(text.to_owned());
        }
    }

    /// An interrupted turn has no reply to send.
    pub(crate) fn interrupt(&self, session_id: SessionId, run_id: RunId) {
        self.take_reply(session_id, run_id);
    }

    fn take_reply(&self, session_id: SessionId, run_id: RunId) -> Option<Reply> {
        // An end alone cannot establish whether an unseen opening reached Codex.
        lock(&self.sent).retain(|(owner, _), sent| {
            *owner != session_id || sent.hand != Hand::Opening || sent.run_id != run_id
        });
        lock(&self.turns).remove(&(session_id, run_id))
    }

    /// Pairs an answer or failure with the turn that produced it.
    pub(crate) fn end_turn(&self, session_id: SessionId, change: &RunStateReport) {
        let Some(Reply { message_id, answer }) = self.take_reply(session_id, change.run_id) else {
            return;
        };
        let turn_record = change.run_id.to_string();
        match &change.entry {
            RunStateEntry::Completed { .. } => self.publish(SessionMessageReading::Answered {
                message_id,
                turn_record,
                answer,
            }),
            RunStateEntry::Failed {
                provider_failure_detail,
                ..
            } => self.publish(SessionMessageReading::Failed {
                message_id,
                turn_record,
                notice: provider_failure_detail
                    .as_ref()
                    .map_or(CODEX_TURN_FAILED_UNNAMED_NOTICE, |detail| detail.as_str())
                    .to_owned(),
            }),
            RunStateEntry::Starting
            | RunStateEntry::Running { .. }
            | RunStateEntry::WaitingForApproval
            | RunStateEntry::WaitingForInput
            | RunStateEntry::Pausing
            | RunStateEntry::Paused
            | RunStateEntry::Interrupted { .. }
            | RunStateEntry::Stopped { .. } => {}
        }
    }

    /// A lost connection retires the live observers. History owns unresolved receipts.
    pub(super) fn forget_session(&self, session_id: SessionId) {
        lock(&self.turns).retain(|(owner, _), _| *owner != session_id);
        lock(&self.sent).retain(|(owner, _), _| *owner != session_id);
    }

    fn publish(&self, reading: SessionMessageReading) {
        if let Some(publisher) = self.readings.port() {
            publisher.publish(reading);
        }
    }
}
