//! The person's answer uses the same restore and provider hand-over as the session's controls.

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::control::{
    AgentRunRecoveryPreviewRequest, AgentRunRecoveryPreviewResponse,
    AgentRunRecoveryResolveRequest, AgentRunRecoveryResolveResponse, RunRecoveryChoice,
    RunRecoveryQuestion, RunRecoveryUndo,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::restore::{
    SessionRestoreOutcome, SessionRestorePreviewRequest, SessionRestoreRequest,
    SessionRestoreScope, SessionRestoreTarget,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_queue::admission::QueueAdmission;
use sidekicks_queue::provider_session::hand_over::RecoveryHandOver;
use sidekicks_queue::service::undo::order::helper::HelperRestore;
use sidekicks_queue::service::undo::order::{RecoveryUndo, UndoError, UndoService};
use sidekicks_recovery::divergence::resolve::RunRecoveryAnswer;
use sidekicks_recovery::divergence::{RecoveryDecisionError, RecoveryDecisions};
use sidekicks_session::checkpoints::put_back::CheckpointFiles;
use sidekicks_session::checkpoints::store::restores::AcceptedRestore;
use tokio_util::sync::CancellationToken;

use crate::orchestration::provider_switch::ProviderSwitches;

/// Session controls used to answer a recovery question.
#[derive(Clone)]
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
    /// Resume only a committed authorization, before the queue releases later work.
    pub(crate) async fn recover_files(&self, stop: &CancellationToken) {
        // Keep the restore state out of startup and the dormant retry loop.
        Box::pin(self.settle_restores(stop, true)).await;
        let service = self.clone();
        let stop = stop.clone();
        self.undo.follow_interrupted(stop.clone(), move || {
            let service = service.clone();
            let stop = stop.clone();
            async move { Box::pin(service.settle_restores(&stop, false)).await }
        });
    }

    async fn settle_restores(&self, stop: &CancellationToken, startup: bool) {
        let grants = match self.undo.pending_restores().await {
            Ok(grants) => grants,
            Err(error) => {
                if !self.undo.defer_interrupted(&error) || startup {
                    tracing::warn!(
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "could not read interrupted restores"
                    );
                }
                return;
            }
        };
        for grant in grants {
            if stop.is_cancelled() {
                break;
            }
            let session = grant.request.session_id;
            if grant.helper.is_some()
                && let Err(error) = self.reconcile_helper(&grant).await
            {
                if !self.undo.defer_interrupted(&error) || startup {
                    tracing::warn!(
                        %session,
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "could not confirm the Sidekick’s interrupted undo"
                    );
                }
                continue;
            }
            let _hold = if let Some((run, _)) = &grant.recovery {
                match self
                    .decisions
                    .recorded_undo(*run, grant.request.client_idempotency_key.clone())
                    .await
                {
                    Ok((hold, request)) if request == grant.request => Some(hold),
                    Ok(_) => {
                        tracing::warn!(%session, "the restore does not match the recovery answer");
                        continue;
                    }
                    Err(error) => {
                        // The transparent Database wrapper forwards SQLite's own source.
                        let cause: &(dyn Error + 'static) =
                            if let RecoveryDecisionError::Database(source) = &error {
                                source
                            } else {
                                &error
                            };
                        if !self.undo.defer_interrupted(cause) || startup {
                            tracing::warn!(
                                %session,
                                error = &RedactedError::new(&error) as &(dyn Error + 'static),
                                "could not verify the recovery answer"
                            );
                        }
                        continue;
                    }
                }
            } else {
                None
            };
            if let Err(error) = self.undo.recover_files(&grant, &self.files, !startup).await
                && (!self.undo.defer_interrupted(&error) || startup)
            {
                tracing::warn!(
                    %session,
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not finish the interrupted restore"
                );
            }
        }
    }

    // This pass runs after the provider resumes and before the queue can
    // start a later turn. Never dispatch the native cut during recovery.
    async fn reconcile_helper(&self, grant: &AcceptedRestore) -> Result<(), DomainError> {
        let (run, _) = grant
            .recovery
            .as_ref()
            .ok_or_else(|| refusal(RecoveryDecisionError::Stale))?;
        let answer = self
            .decisions
            .answer(
                *run,
                &grant.request.client_idempotency_key,
                RunRecoveryChoice::UndoToAgreed,
                None,
            )
            .await
            .map_err(refusal)?;
        let current = self
            .undo
            .awaiting_helper(answer.request())
            .await
            .map_err(undo_failure)?
            .filter(|current| current.identity() == grant.identity())
            .ok_or_else(|| refusal(RecoveryDecisionError::Stale))?;
        answer
            .confirm_helper(&self.switches.providers, &current)
            .await
            .map_err(refusal)
    }

    /// Preview the point named by this specific open question, without ending its turn.
    pub(super) async fn preview(
        &self,
        request: AgentRunRecoveryPreviewRequest,
    ) -> Result<AgentRunRecoveryPreviewResponse, DomainError> {
        let answer = self
            .decisions
            .answer(
                request.run_id,
                &request.question_id,
                RunRecoveryChoice::UndoToAgreed,
                None,
            )
            .await
            .map_err(refusal)?;
        if answer.question().subagent_id.is_some() {
            self.undo
                .check_helper_review(answer.request())
                .await
                .map_err(undo_failure)?;
        }
        Ok(self.review(&answer).await?.0)
    }

    /// Only a recorded cut can resume after its answer closed the original question.
    pub(super) async fn resolve(
        &self,
        request: AgentRunRecoveryResolveRequest,
        device: DeviceId,
    ) -> Result<AgentRunRecoveryResolveResponse, DomainError> {
        let choice = request.choice;
        let answer = match self
            .decisions
            .answer(
                request.run_id,
                &request.question_id,
                choice,
                request.revision.as_ref().map(FreeFormText::as_str),
            )
            .await
        {
            Ok(answer) => answer,
            Err(RecoveryDecisionError::Stale)
                if choice == RunRecoveryChoice::UndoToAgreed && request.revision.is_none() =>
            {
                let consent = request
                    .undo
                    .ok_or_else(|| refusal(RecoveryDecisionError::Stale))?;
                let (_hold, restore) = self
                    .decisions
                    .recorded_undo(request.run_id, request.question_id)
                    .await
                    .map_err(refusal)?;
                return self
                    .resume_undo(restore, request.run_id, device, consent)
                    .await;
            }
            Err(error) => return Err(refusal(error)),
        };
        match choice {
            RunRecoveryChoice::UndoToAgreed => {
                let consent = request
                    .undo
                    .ok_or_else(|| refusal(RecoveryDecisionError::Stale))?;
                return Box::pin(self.undo_to_agreed(answer, device, consent)).await;
            }
            RunRecoveryChoice::HandOver => {
                let position = answer.request();
                let session_id = position.session_id;
                let digest = {
                    let original = serde_json::to_value((request, device)).map_err(failed)?;
                    digest_canonical_json(&original).map_err(failed)?
                };
                let sessions = &self.switches.sessions;
                if sessions
                    .reconcile_hand_over(session_id, Some((&position, &digest)))
                    .await
                    .map_err(failed)?
                    .is_none()
                {
                    // Keep the two bindings and their hold through settlement and delivery
                    // without reserving space for them in every recovery answer.
                    let prepared = self
                        .switches
                        .recovery_brief(answer.question())
                        .await
                        .map(Box::new)
                        .map_err(failed)?;
                    answer
                        .settle(&self.switches.providers, None)
                        .await
                        .map_err(refusal)?;
                    let claim = RecoveryHandOver {
                        request: position.clone(),
                        digest: digest.clone(),
                        source: prepared.source,
                    };
                    let delivery = self
                        .admission
                        .send_hand_over(session_id, prepared.target, prepared.brief, Some(claim))
                        .await;
                    match delivery {
                        Ok(delivered) => delivered.settled(
                            sessions
                                .hand_over_sent(&position, &digest)
                                .await
                                .map_err(failed),
                            failed,
                        )?,
                        Err(error) => {
                            if sessions
                                .reconcile_hand_over(session_id, Some((&position, &digest)))
                                .await
                                .map_err(failed)?
                                .is_none()
                            {
                                return Err(failed(error));
                            }
                            tracing::warn!(
                                error = &RedactedError::new(&*error) as &(dyn Error + 'static),
                                "the provider received the brief but its run could not start"
                            );
                        }
                    }
                }
                answer.committed();
            }
            RunRecoveryChoice::KeepProvider | RunRecoveryChoice::ContinueProvider => {
                let pending = if answer.question().subagent_id.is_some() {
                    self.undo
                        .awaiting_helper(answer.request())
                        .await
                        .map_err(undo_failure)?
                } else {
                    None
                };
                answer
                    .settle(&self.switches.providers, pending.as_ref())
                    .await
                    .map_err(refusal)?;
            }
        }
        Ok(AgentRunRecoveryResolveResponse::Resolved {
            run: answer.response().await.map_err(refusal)?,
        })
    }

    async fn review(
        &self,
        answer: &RunRecoveryAnswer<'_>,
    ) -> Result<(AgentRunRecoveryPreviewResponse, Option<Box<HelperRestore>>), DomainError> {
        let session_id = answer.question().session_id;
        let RunRecoveryQuestion::ProviderAhead {
            anchor_cursor,
            cut_before_cursor,
        } = &answer.question().question
        else {
            return Err(refusal(RecoveryDecisionError::Stale));
        };
        let helper = answer
            .helper_restore(&self.switches.providers)
            .await
            .map_err(refusal)?;
        let (target, preview) = if let Some(plan) = &helper {
            let target = SessionRestoreTarget::Snapshot {
                snapshot_id: plan.cut.point.checkpoint_id.clone(),
            };
            let preview = self
                .undo
                .preview_helper(plan, &self.files)
                .await
                .map_err(undo_failure)?;
            (target, preview)
        } else {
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
            (target, preview)
        };
        let reviewed = serde_json::to_value((
            answer.request(),
            &target,
            &preview,
            helper.as_ref().map(|plan| &plan.cut),
        ))
        .map_err(failed)?;
        Ok((
            AgentRunRecoveryPreviewResponse {
                target,
                preview,
                preview_digest: digest_canonical_json(&reviewed).map_err(failed)?,
            },
            helper,
        ))
    }

    // The queue keeps this work alive even if the retrying client disconnects.
    async fn resume_undo(
        &self,
        restore: SessionRestoreRequest,
        run_id: RunId,
        device: DeviceId,
        consent: RunRecoveryUndo,
    ) -> Result<AgentRunRecoveryResolveResponse, DomainError> {
        let result = self
            .undo
            .restore(
                restore,
                device,
                Arc::clone(&self.files),
                Some(RecoveryUndo {
                    run_id,
                    consent,
                    settlement: None,
                    helper: None,
                }),
            )
            .await
            .map_err(undo_failure)?;
        Ok(AgentRunRecoveryResolveResponse::Undo {
            result: Box::new(result),
        })
    }

    async fn undo_to_agreed(
        &self,
        answer: RunRecoveryAnswer<'_>,
        device: DeviceId,
        consent: RunRecoveryUndo,
    ) -> Result<AgentRunRecoveryResolveResponse, DomainError> {
        if answer.question().subagent_id.is_some()
            && let Some(grant) = self
                .undo
                .awaiting_helper(answer.request())
                .await
                .map_err(undo_failure)?
        {
            if grant.device != device
                || grant.recovery.as_ref() != Some(&(answer.question().run_id, consent.clone()))
            {
                return Err(refusal(RecoveryDecisionError::Stale));
            }
            answer
                .confirm_helper(&self.switches.providers, &grant)
                .await
                .map_err(refusal)?;
            return self
                .resume_undo(grant.request, answer.question().run_id, device, consent)
                .await;
        }
        let (review, helper) = self.review(&answer).await?;
        if review.preview_digest != consent.preview_digest {
            return Ok(AgentRunRecoveryResolveResponse::PreviewChanged {
                review: Box::new(review),
            });
        }
        // The digest covers the preview in full, including file comparisons, shared
        // changes and stops. Only a restart can require additional consented stops.
        let preview = review.preview;
        let restarting = consent.restart_stops.is_some();
        let result = self
            .undo
            .restore(
                SessionRestoreRequest {
                    session_id: answer.question().session_id,
                    target: review.target,
                    scope: SessionRestoreScope::ConversationAndFiles,
                    client_idempotency_key: answer.request().id,
                    include_also_changed: if consent.include_also_changed {
                        preview.also_changed_by
                    } else {
                        Vec::new()
                    },
                    compared_files: preview.compared_files,
                    restart_agreed: consent.restart_stops.as_ref().map(|_| true),
                    stops: consent.restart_stops.clone().unwrap_or(preview.stops),
                    resend: None,
                },
                device,
                Arc::clone(&self.files),
                Some(RecoveryUndo {
                    run_id: answer.question().run_id,
                    consent,
                    settlement: if helper.is_none() {
                        Some(answer.rollback().map_err(refusal)?)
                    } else {
                        None
                    },
                    helper,
                }),
            )
            .await
            .map_err(|error| {
                if matches!(error, UndoError::Unfinished(_)) {
                    answer.committed();
                }
                undo_failure(error)
            })?;
        if !restarting && matches!(result, SessionRestoreOutcome::StopsChanged { .. }) {
            // A stop appeared after our review. Show the whole current preview again,
            // so the next answer agrees to the same stops that it displays.
            return Ok(AgentRunRecoveryResolveResponse::PreviewChanged {
                review: Box::new(self.review(&answer).await?.0),
            });
        }
        if let SessionRestoreOutcome::RestoreFinished { restored, .. } = &result
            && restored.has_conversation()
        {
            // The cut and resolution committed together, even if the file half failed.
            answer.committed();
        }
        Ok(AgentRunRecoveryResolveResponse::Undo {
            result: Box::new(result),
        })
    }
}

fn refusal(error: RecoveryDecisionError) -> DomainError {
    let code = match error {
        RecoveryDecisionError::NotFound => RefusalCode::AgentRunNotFound,
        RecoveryDecisionError::Stale => RefusalCode::AgentRunInvalidTransition,
        RecoveryDecisionError::HelperUnavailable(_) => RefusalCode::AgentRunRecoveryFailed,
        RecoveryDecisionError::Tree(_)
        | RecoveryDecisionError::Pool(_)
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

fn undo_failure(error: UndoError) -> DomainError {
    // An earlier undo refused this request before admission. The caller can
    // show the cause immediately without following an uncertain recovery.
    let code = if matches!(error, UndoError::EarlierUndo) {
        error.refusal_code()
    } else if matches!(
        error,
        UndoError::Unfinished(_) | UndoError::HelperUnavailable(_)
    ) {
        RefusalCode::AgentRunRecoveryFailed
    } else {
        return failed(error);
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
