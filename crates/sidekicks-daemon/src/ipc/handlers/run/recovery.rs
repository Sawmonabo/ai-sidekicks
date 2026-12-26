//! The person's answer uses the same restore and provider hand-over as the session's controls.

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::control::{
    AgentRunControlResponse, AgentRunRecoveryResolveRequest, RunRecoveryChoice, RunRecoveryQuestion,
};
use sidekicks_contracts::session::restore::{
    SessionRestoreOutcome, SessionRestorePreviewRequest, SessionRestoreRequest,
    SessionRestoreScope, SessionRestoreTarget, SessionRestoredScope,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_queue::admission::QueueAdmission;
use sidekicks_queue::service::undo::order::UndoService;
use sidekicks_recovery::divergence::resolve::RunRecoveryAnswer;
use sidekicks_recovery::divergence::{RecoveryDecisionError, RecoveryDecisions};
use sidekicks_session::checkpoints::put_back::CheckpointFiles;

use crate::orchestration::provider_switch::ProviderSwitches;

/// Session controls used to answer a recovery question.
pub(crate) struct RunRecovery {
    /// The shared question reader and settlement writer.
    pub(crate) decisions: Arc<RecoveryDecisions>,
    /// The provider's hand-over brief and driver registry.
    pub(crate) switches: Arc<ProviderSwitches>,
    /// Delivers a hand-over to its fresh conversation.
    pub(crate) admission: Arc<QueueAdmission>,
    /// The session's undo order.
    pub(crate) undo: Arc<UndoService>,
    /// Puts back the files at the agreed point.
    pub(crate) files: Arc<CheckpointFiles>,
}

impl RunRecovery {
    /// Answers only the question the run still holds. A failed provider act refuses the call.
    pub(super) async fn resolve(
        &self,
        request: AgentRunRecoveryResolveRequest,
        device: DeviceId,
    ) -> Result<AgentRunControlResponse, DomainError> {
        let choice = request.choice;
        let answer = self.decisions.answer(request).await.map_err(refusal)?;
        match choice {
            RunRecoveryChoice::UndoToAgreed => self.undo_to_agreed(&answer, device).await?,
            RunRecoveryChoice::HandOver => {
                let session_id = answer.question().session_id;
                let (target, brief) = self
                    .switches
                    .recovery_brief(answer.question())
                    .await
                    .map_err(failed)?;
                answer
                    .settle(&self.switches.providers)
                    .await
                    .map_err(refusal)?;
                let delivered = self
                    .admission
                    .send_hand_over(session_id, target, brief)
                    .await
                    .map_err(failed)?;
                delivered.settled(answer.hand_over_sent().await.map_err(refusal), failed)?;
            }
            RunRecoveryChoice::KeepProvider | RunRecoveryChoice::ContinueProvider => {
                answer
                    .settle(&self.switches.providers)
                    .await
                    .map_err(refusal)?;
            }
        }
        answer.response().await.map_err(refusal)
    }

    async fn undo_to_agreed(
        &self,
        answer: &RunRecoveryAnswer<'_>,
        device: DeviceId,
    ) -> Result<(), DomainError> {
        let session_id = answer.question().session_id;
        let RunRecoveryQuestion::ProviderAhead {
            anchor_cursor,
            cut_before_cursor,
        } = &answer.question().question
        else {
            return Err(refusal(RecoveryDecisionError::Stale));
        };
        let target = match cut_before_cursor {
            Some(cursor) => SessionRestoreTarget::Message {
                anchor_cursor: cursor.clone(),
            },
            None => SessionRestoreTarget::AfterTurn {
                anchor_cursor: anchor_cursor.clone(),
            },
        };
        let scope = SessionRestoreScope::ConversationAndFiles;
        let preview = self
            .undo
            .preview(
                SessionRestorePreviewRequest {
                    session_id,
                    scope,
                    target: target.clone(),
                },
                &self.files,
            )
            .await
            .map_err(failed)?;
        let outcome = self
            .undo
            .restore(
                SessionRestoreRequest {
                    session_id,
                    target,
                    scope,
                    client_idempotency_key: answer.undo_key(),
                    include_also_changed: Vec::new(),
                    compared_files: preview.compared_files,
                    stops: preview.stops,
                    restart_agreed: None,
                    resend: None,
                },
                device,
                Arc::clone(&self.files),
                answer.rollback().map_err(refusal)?,
            )
            .await
            .map_err(failed)?;
        if matches!(
            outcome,
            SessionRestoreOutcome::RestoreFinished {
                restored: SessionRestoredScope::ConversationAndFiles,
                ..
            }
        ) {
            Ok(())
        } else {
            Err(failed(
                "the conversation and its files could not both be restored",
            ))
        }
    }
}

fn refusal(error: RecoveryDecisionError) -> DomainError {
    let code = match error {
        RecoveryDecisionError::NotFound => RefusalCode::AgentRunNotFound,
        RecoveryDecisionError::Stale => RefusalCode::AgentRunInvalidTransition,
        RecoveryDecisionError::Pool(_)
        | RecoveryDecisionError::Database(_)
        | RecoveryDecisionError::Anchors(_)
        | RecoveryDecisionError::Log(_)
        | RecoveryDecisionError::Agent(_)
        | RecoveryDecisionError::Event(_)
        | RecoveryDecisionError::Driver(_)
        | RecoveryDecisionError::Provider(_)
        | RecoveryDecisionError::Draft(_)
        | RecoveryDecisionError::Append(_)
        | RecoveryDecisionError::Run(_)
        | RecoveryDecisionError::Approvals(_) => return failed(error),
    };
    DomainError::new(error.to_string(), code).with_source(error)
}

fn failed(error: impl Into<Box<dyn Error + Send + Sync>>) -> DomainError {
    DomainError::new(
        "The recovery choice could not be applied",
        RefusalCode::AgentRunRecoveryFailed,
    )
    .with_source(error)
}
