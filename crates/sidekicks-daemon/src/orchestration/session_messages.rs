//! Messages between sessions: one service sends a message, stages the files it names into the
//! receiver, follows it to its final state from the readings every driver publishes, and hands the
//! receiving turn's answer back to the sender.

use std::sync::Arc;

use sidekicks_artifact::staging::StagedAttachmentStore;
use sidekicks_provider::port::session_message_reading_publisher::{
    SessionMessageReading, SessionMessageReadingPublisher,
};

use crate::orchestration::session_directory::SessionDirectory;
use crate::orchestration::session_messages::states::{SendMove, SendStates};

pub(crate) mod send;
pub(crate) mod states;

/// The daemon's one sender of messages between sessions, built once at its start and registered
/// as the drivers' session message readings publisher.
pub(crate) struct SessionMessageService {
    /// The directory a target is resolved by, and the drivers it is reached through.
    #[expect(
        dead_code,
        reason = "read by a send, which the session_send tool calls"
    )]
    pub(crate) directory: Arc<SessionDirectory>,
    /// Each session's staged set, which a message's files stage into.
    #[expect(
        dead_code,
        reason = "read by a send, which the session_send tool calls"
    )]
    pub(crate) staging: Arc<StagedAttachmentStore>,
    /// Every open send.
    pub(crate) states: SendStates,
}

impl SessionMessageReadingPublisher for SessionMessageService {
    fn publish(&self, reading: SessionMessageReading) {
        match self.states.read(reading) {
            Some(SendMove::Moved {
                sender_session_id,
                state,
            }) => {
                tracing::debug!(%sender_session_id, ?state, "a session message moved");
            }
            Some(SendMove::Answered {
                sender_session_id,
                turn_record,
                answer,
            }) => {
                tracing::debug!(
                    %sender_session_id,
                    %turn_record,
                    has_answer = answer.is_some(),
                    "a session message's turn ended with its answer"
                );
            }
            None => {}
        }
    }
}
