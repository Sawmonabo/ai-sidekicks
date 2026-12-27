//! The original recovery request and the write that retires it, including after restart.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::run::control::{AgentRunRecoveryResolvedPayload, RunRecoveryChoice};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventDraftError};

/// Stored questions and answers, in the order expected by the question reader.
pub const RECOVERY_EVENT_TYPES: [&str; 2] = [
    SessionEventType::AgentRunRecoveryRequested.as_str(),
    SessionEventType::AgentRunRecoveryResolved.as_str(),
];

/// The position of an unanswered request in the original session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecoveryRequest {
    /// Session holding the question.
    pub session_id: SessionId,
    /// Original run, even after the destination starts.
    pub run_id: RunId,
    /// The event id doubles as the provider message id for a hand-over.
    pub id: ClientUuid,
    /// Original position in the session.
    pub sequence: i64,
}

impl RecoveryRequest {
    /// The original question is the one physical message even across a retry.
    pub fn message_id(&self) -> Result<QueueItemId, sidekicks_contracts::wire::id::IdError> {
        QueueItemId::new(self.id.as_str())
    }

    /// Require that no answer or replacement intervened.
    pub fn guard(&self) -> WriteStatement {
        WriteStatement {
            sql: Cow::Borrowed(
                "SELECT 1 FROM session_events AS question
                 WHERE question.session_id = ? AND question.run_id = ? AND question.sequence = ?
                   AND question.id = ? AND question.type = ? AND NOT EXISTS (
                     SELECT 1 FROM session_events AS later
                      WHERE later.run_id = question.run_id AND later.sequence > question.sequence
                        AND later.type IN (question.type, ?))",
            ),
            bindings: StatementBindings::Positional(vec![
                self.session_id.text().as_str().to_owned().into(),
                self.run_id.text().as_str().to_owned().into(),
                self.sequence.into(),
                self.id.as_str().to_owned().into(),
                RECOVERY_EVENT_TYPES[0].to_owned().into(),
                RECOVERY_EVENT_TYPES[1].to_owned().into(),
            ]),
            expected_row_count: Some(1),
        }
    }

    /// Record only the accepted choice, guarded by the original request.
    pub fn resolved(
        &self,
        choice: RunRecoveryChoice,
    ) -> Result<SessionEventDraft, SessionEventDraftError> {
        SessionEventDraft::of_session(
            self.session_id,
            &SessionEvent::AgentRunRecoveryResolved(AgentRunRecoveryResolvedPayload {
                session_id: self.session_id,
                run_id: self.run_id,
                choice,
            }),
        )
    }
}
