//! Codex's own review of a set of changes, started with `review/start` as the turn of the run the
//! queue admitted: sent on the binding the daemon opened for that run, with the run waiting as the
//! turn starting next, so every row of the turn has a run. Its start is recorded once Codex took
//! the request; its end once Codex leaves review mode.

use std::sync::Arc;

use serde::Deserialize;
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::session::controls::methods::SessionReviewTarget;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::params_and_results::StartRunParams;
use sidekicks_provider::driver::delivery_dispatch::{DeliveryOrigin, dispatch_delivery};
use sidekicks_provider::driver::ports::resolve_review_range;
use sidekicks_provider::driver::session_control::ProviderSessionHandle;
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::run::delivery::InboundDelivery;
use sidekicks_std::keyed_lock::KeyHold;
use tokio_util::sync::CancellationToken;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{REVIEW_START_METHOD, ReviewStartParams, ReviewTarget};
use crate::run::routes::CodexRunBinding;
use crate::run::start::record::{CodexTurnBegin, CodexTurnKind, CodexTurnStartOutcome};
use crate::run::start::{CODEX_TURN_START_TIMEOUT, CodexRunStart, wait_out_stopped_turns};
use crate::run::turn_end_waiters::CodexTurnEndDeadline;
use crate::session::errors::CodexError;
use crate::session::establishment::continuation::receipt::unconfirmed;
use crate::session::inbound::CodexSessionInboundSender;
use crate::transport::connection::read_codex_object;

// An inline review must acknowledge the thread that took the request.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewReceipt {
    review_thread_id: String,
}

impl CodexRunStart {
    /// Starts Codex's own review of `target` as the turn of the run the queue admitted in
    /// `params`, on the binding the daemon opened for it, after a config fork in flight and once
    /// every turn the daemon is stopping ended, within one turn-start deadline. A run whose review
    /// did not start keeps no route. Fails as [`Self::start_run`] does for a message.
    pub(super) async fn start_queued_review(
        self: &Arc<Self>,
        params: &StartRunParams,
        target: SessionReviewTarget,
        agent_opening: Option<Arc<ProviderSessionHandle>>,
    ) -> Result<(), CodexError> {
        let opening = &params.opening;
        let session_id = opening.session_id;
        self.dependencies.config_forks.join(session_id).await;
        let inbound = self.dependencies.slots.require_live(session_id)?;
        // Before the run's route is recorded: the end of its own interrupted turn forgets it.
        let deadline = CodexTurnEndDeadline::new(CODEX_TURN_START_TIMEOUT);
        wait_out_stopped_turns(&inbound, &deadline).await?;
        let run_id = params.run_id;
        let binding = CodexRunBinding {
            session_id,
            binding_id: opening.binding_id.clone(),
            agent_id: opening.agent_id,
            step_bound: params.step_bound,
        };
        let begin = CodexTurnBegin {
            grants: Vec::new(),
            peer_guard: None,
            approval: None,
            agent_opening,
            delivery: params.delivery.clone(),
            run_id,
            turn: CodexTurnKind::Review {
                target,
                model: params.model.as_ref().map(|model| model.as_str().to_owned()),
                larger_window: params.larger_window,
                effort: params.effort.clone(),
                output_speed: params
                    .output_speed
                    .as_ref()
                    .map(|level| level.as_str().to_owned()),
            },
            binding_id: opening.binding_id.clone(),
            withdrawn: CancellationToken::new(),
        };
        self.withdrawable(inbound, begin, deadline, Some(binding))
            .await
    }

    /// Records the review once Codex accepts its request. Fails on refusal or lost delivery.
    pub(super) async fn send_review_turn(
        &self,
        hold: &KeyHold<'_, SessionId>,
        inbound: &CodexSessionInboundSender,
        begin: CodexTurnBegin,
        target: SessionReviewTarget,
        deadline: &CodexTurnEndDeadline,
    ) -> Result<(), CodexError> {
        let session_id = inbound.session_id();
        let run_id = begin.run_id;
        let withdrawn = begin.withdrawn.clone();
        // Resolve before adopting the binding so a failed read leaves no starting turn.
        let review = match target {
            SessionReviewTarget::WorkingTree => ReviewTarget::UncommittedChanges,
            SessionReviewTarget::Staged => ReviewTarget::Custom {
                instructions: "Review only the changes staged for commit, as `git diff --cached` \
                               shows them. Leave out unstaged and untracked changes."
                    .to_owned(),
            },
            SessionReviewTarget::Branch => {
                let contexts = &self.dependencies.spawn_contexts;
                let range = tokio::select! {
                    biased;
                    () = withdrawn.cancelled() => return Err(CodexError::TurnWithdrawn { run_id }),
                    () = inbound.closed() => return Err(CodexError::SessionClosed { session_id }),
                    result = tokio::time::timeout_at(
                        deadline.at(), resolve_review_range(contexts, session_id, run_id)
                    ) => result.map_err(|error| CodexError::PortFailed {
                        port: contexts.port_name(),
                        cause: Box::new(error),
                    })?.map_err(CodexError::Driver)?,
                };
                // Codex's baseBranch diff includes tracked working changes.
                ReviewTarget::Custom {
                    instructions: format!(
                        "Review only the committed changes on this branch, as `git diff {range}` \
                         shows them. Leave out staged, unstaged and untracked changes."
                    ),
                }
            }
        };
        let send = self.begin_turn(hold, inbound, begin, deadline).await?;
        let reply = send
            .connection
            .request_turn_start(
                REVIEW_START_METHOD,
                &ReviewStartParams {
                    delivery: None,
                    target: review,
                    thread_id: send.thread_id.clone(),
                },
                deadline.remaining(),
                run_id,
                &withdrawn,
                send.bridge.as_deref(),
            )
            .await
            .and_then(|reply| {
                read_codex_object::<ReviewReceipt>(reply.get())
                    .filter(|receipt| receipt.review_thread_id == send.thread_id)
                    .map(|_| reply)
                    .ok_or_else(|| unconfirmed(REVIEW_START_METHOD))
            });
        let outcome = CodexTurnStartOutcome::of_request(reply, REVIEW_START_METHOD);
        self.settle_turn(inbound, run_id, send.accepted, outcome)
            .await?;
        record_review_started(&*self.dependencies.dispatch, session_id, target).await;
        Ok(())
    }
}

// Posts the review's start notice.
async fn record_review_started(
    dispatch: &dyn InboundDispatch,
    session_id: SessionId,
    target: SessionReviewTarget,
) {
    Box::pin(dispatch_delivery(
        dispatch,
        DeliveryOrigin {
            provider: DESCRIPTOR.provider_id(),
            provider_account_id: None,
            raw_wire_type: Some(REVIEW_START_METHOD),
        },
        InboundDelivery::SessionNotice {
            session_id,
            notice: SessionNoticePostedPayload::Notice(SessionNotice::ReviewStarted {
                session_id,
                target,
            }),
        },
    ))
    .await;
}
