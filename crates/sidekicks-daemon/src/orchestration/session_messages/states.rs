//! Where each open send stands: one small entry per message the daemon sent and has not seen to a
//! final state, moved by the readings a driver publishes and dropped at its final state.

use std::collections::HashMap;
use std::sync::Mutex;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::port::session_message_reading_publisher::SessionMessageReading;

/// Where one send stands, in the send row's own state words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SendState {
    /// Handed to the driver, which says nothing yet of its arrival.
    Sent,
    /// The receiver's inbound setting holds it for its person.
    Held,
    /// The receiver took it in.
    Delivered,
    /// The receiver, or a guard on the way, refused it, in the provider's words.
    Refused(String),
    /// It ended without reaching its receiver.
    NotDelivered,
}

/// One open send: who sent it and whether its answer goes back.
#[derive(Clone, Debug)]
struct OpenSend {
    sender_session_id: SessionId,
    // Whether the send ends at delivered: a message the caller's own running turn absorbs, or one
    // to a hosted receiver, whose turn end no reading reports.
    rests_at_delivered: bool,
}

/// What a reading did to an open send, for the service to act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SendMove {
    /// The send moved to `state`; a final state dropped its entry.
    Moved {
        /// The sending session.
        sender_session_id: SessionId,
        /// Where the send stands now.
        state: SendState,
    },
    /// The turn the message started ended; its answer goes back to the sender, once per turn.
    Answered {
        /// The sending session.
        sender_session_id: SessionId,
        /// The record that started the turn, the same for every message one turn answers.
        turn_record: String,
        /// The answer's text: the turn's last reply, or the failure's own notice.
        answer: Option<String>,
    },
}

/// Every open send, keyed by the daemon's id for its message.
#[derive(Debug, Default)]
pub(crate) struct SendStates {
    open: Mutex<HashMap<String, OpenSend>>,
}

impl SendStates {
    /// Opens the entry of a message `sender_session_id` sent under `message_id`, which the driver
    /// took; `rests_at_delivered` for a send no reported turn end answers.
    #[expect(
        dead_code,
        reason = "a send opens its entry once the session_send tool sends"
    )]
    pub(crate) fn open(
        &self,
        message_id: String,
        sender_session_id: SessionId,
        rests_at_delivered: bool,
    ) {
        let entry = OpenSend {
            sender_session_id,
            rests_at_delivered,
        };
        self.lock().insert(message_id, entry);
    }

    /// Drops the entry of a message the driver failed or refused as it was handed over.
    #[expect(
        dead_code,
        reason = "a send closes its entry once the session_send tool sends"
    )]
    pub(crate) fn close(&self, message_id: &str) {
        self.lock().remove(message_id);
    }

    /// Moves the send a reading names; `None` for a reading about no open send, such as one at a
    /// final state already, which is logged, or a message to the daemon's own address.
    pub(crate) fn read(&self, reading: SessionMessageReading) -> Option<SendMove> {
        let (message_id, next) = match reading {
            SessionMessageReading::Held { message_id } => {
                (message_id, Next::State(SendState::Held))
            }
            SessionMessageReading::Delivered { message_id } => {
                (message_id, Next::State(SendState::Delivered))
            }
            SessionMessageReading::Arrived(arrival) => {
                (arrival.message_id, Next::State(SendState::Delivered))
            }
            SessionMessageReading::Refused {
                message_id,
                reason,
                drop_reason,
            } => {
                let words = reason.or(drop_reason).unwrap_or_default();
                (message_id, Next::State(SendState::Refused(words)))
            }
            SessionMessageReading::NotDelivered { message_id } => {
                (message_id, Next::State(SendState::NotDelivered))
            }
            // The daemon holds a given-back message to deliver again, so it stays sent.
            SessionMessageReading::GivenBack { message_id } => {
                (message_id, Next::State(SendState::Sent))
            }
            SessionMessageReading::Answered {
                message_id,
                turn_record,
                answer,
            } => (
                message_id,
                Next::Answer {
                    turn_record,
                    answer,
                },
            ),
            SessionMessageReading::Failed { message_id, notice } => (
                message_id.clone(),
                Next::Answer {
                    turn_record: message_id,
                    answer: Some(notice),
                },
            ),
            SessionMessageReading::NotReachable { message_id, .. } => {
                (message_id, Next::State(SendState::NotDelivered))
            }
            SessionMessageReading::FarReply(_) => return None,
        };
        let mut open = self.lock();
        let Some(entry) = open.get(&message_id) else {
            tracing::debug!(%message_id, "a reading about no open send is left unread");
            return None;
        };
        let sender_session_id = entry.sender_session_id;
        match next {
            Next::State(state) => {
                // A send no reported turn end answers is dropped at delivered.
                let is_final = matches!(state, SendState::Refused(_) | SendState::NotDelivered)
                    || (entry.rests_at_delivered && state == SendState::Delivered);
                if is_final {
                    open.remove(&message_id);
                }
                Some(SendMove::Moved {
                    sender_session_id,
                    state,
                })
            }
            Next::Answer {
                turn_record,
                answer,
            } => {
                open.remove(&message_id);
                Some(SendMove::Answered {
                    sender_session_id,
                    turn_record,
                    answer,
                })
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, OpenSend>> {
        self.open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

// What one reading moves a send to: a state, or the end of the turn it started.
enum Next {
    State(SendState),
    Answer {
        turn_record: String,
        answer: Option<String>,
    },
}
