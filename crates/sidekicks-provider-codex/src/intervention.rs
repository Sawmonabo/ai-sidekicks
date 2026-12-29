//! Routes a normalized intervention onto Codex's native operation: a steer, the delivery of a
//! message the run queue held, onto `turn/steer` with its picked skills and staged files, and an
//! interrupt onto `turn/interrupt`. A review is refused, as Codex runs one only as a turn of its
//! own.
//!
//! The steer's idempotency key rides the wire unchanged as `clientUserMessageId`; `turn/interrupt`
//! has no such field, and a minted key would defeat the queue's dedupe on retry. `turn/steer`
//! answers `{ turnId }`, so `applied` needs the targeted turn back; `turn/interrupt` answers an
//! empty object, so the absence of an error is its evidence, and the interrupt answers the steers
//! Codex dropped as `canceled`. No shape check is made: the wire is additive, and a new member
//! must not degrade every interrupt.

use std::sync::Arc;

use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageText, QueueItemId, QueuedSkillPick};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::RunOpeningItem;
use sidekicks_provider::driver::run_control::{
    ApplyInterventionParams, ApplyInterventionResponse, InterventionResultStatus,
    SteerTurnEndedError, WaitingMessage,
};

use crate::hooks::pause::CodexRunPauses;
use crate::run::control::CodexRunControl;
use crate::run::routes::CodexHelperRoute;

/// A steer can name an exact turn or follow a task's original conversation.
#[derive(Clone)]
pub(crate) enum CodexSteerTarget {
    /// A specific turn chosen before registration.
    Turn(String),
    /// An admitted helper on its own exact turn and subscription.
    Helper {
        /// The route observed before registering the message.
        route: Box<CodexHelperRoute>,
        /// A newly armed hold stops the write as well.
        pauses: Arc<CodexRunPauses>,
        /// Only a continue may steer through the original held call.
        held: bool,
    },
    /// The native caller, even if the same session has since forked.
    Caller(sidekicks_contracts::session::id::SessionId),
}

/// One steer, as handed to the runtime.
pub(crate) struct CodexSteerRunRequest {
    /// The message's origin when the steer becomes a queued input.
    pub(crate) origin: sidekicks_provider::outbound_text::OutboundTextOrigin,
    /// The run the message goes to.
    pub(crate) run_id: RunId,
    /// The instruction to implement a plan is only for a running Build turn.
    pub(crate) requires_build: bool,
    /// The message's words; blank on a message of files alone.
    pub(crate) content: MessageText,
    /// The skills picked for the message, in the order picked.
    pub(crate) skills: Vec<QueuedSkillPick>,
    /// The message's staged files, in staging order.
    pub(crate) attachments: Vec<ArtifactId>,
    /// An additional restriction on the live turn.
    pub(crate) target: Option<CodexSteerTarget>,
    /// The message's own id, placed on the wire unchanged.
    pub(crate) client_idempotency_key: QueueItemId,
}

/// What `turn/steer` acknowledged; both turn ids travel so a different turn can be told apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexSteerAcknowledgment {
    /// The turn the runtime put on the wire as `expectedTurnId`.
    pub(crate) targeted_turn_id: String,
    /// The turn the provider's answer named, or `None` when it named none.
    pub(crate) acknowledged_turn_id: Option<String>,
}

impl CodexRunControl {
    /// Routes one intervention onto its native operation and answers `applied`, or `degraded` for
    /// a steer Codex acknowledged on another turn or none. A transport, run-state or file-binding
    /// failure returns the runtime's error.
    pub(crate) async fn apply_intervention(
        &self,
        params: ApplyInterventionParams,
    ) -> Result<ApplyInterventionResponse, DriverError> {
        let mut canceled = Vec::new();
        let status = match params {
            ApplyInterventionParams::Steer {
                target_run_id,
                client_idempotency_key,
                payload,
                expected_run_version: _,
            } => {
                // Codex keeps nothing for after a turn, so the queue hands it no review, which runs
                // as a turn of its own.
                let RunOpeningItem::Message {
                    content,
                    attachments,
                    skills,
                } = payload.item
                else {
                    return Err(DomainError::new(
                        "Codex takes no review into a running turn",
                        RefusalCode::ProviderCapabilityUnsupported,
                    )
                    .into());
                };
                let helper = self.dependencies.run_routes.helper_route(target_run_id);
                if let Some(route) = &helper
                    && (payload.requires_build
                        || payload
                            .expected_turn_id
                            .as_ref()
                            .is_some_and(|turn| Some(turn) != route.turn_id.as_ref()))
                {
                    return Err(SteerTurnEndedError {
                        run_id: target_run_id,
                    }
                    .into());
                }
                let held = self
                    .dependencies
                    .helper_pauses
                    .thread_paused_for(&target_run_id);
                if let Some(route) = &helper
                    && (held.is_some() || !route.can_steer_directly())
                {
                    if !route.has_hooks {
                        return Err(SteerTurnEndedError {
                            run_id: target_run_id,
                        }
                        .into());
                    }
                    let message = WaitingMessage {
                        origin: payload.origin,
                        id: client_idempotency_key,
                        content,
                        attachments,
                        skills,
                    };
                    self.send_helper_messages(
                        target_run_id,
                        route.clone(),
                        vec![message],
                        payload.rank,
                    )
                    .await?;
                    InterventionResultStatus::Applied
                } else {
                    let target = match helper {
                        Some(route) => Some(CodexSteerTarget::Helper {
                            route: Box::new(route),
                            pauses: Arc::clone(&self.dependencies.helper_pauses),
                            held: false,
                        }),
                        None => payload.expected_turn_id.map(CodexSteerTarget::Turn),
                    };
                    let acknowledgment = self
                        .steer_run(CodexSteerRunRequest {
                            origin: payload.origin,
                            run_id: target_run_id,
                            requires_build: payload.requires_build,
                            content,
                            skills,
                            attachments,
                            target,
                            client_idempotency_key,
                        })
                        .await?;
                    // Another turn or none degrades: neither shows the targeted turn was steered.
                    if acknowledgment.acknowledged_turn_id.as_ref()
                        == Some(&acknowledgment.targeted_turn_id)
                    {
                        InterventionResultStatus::Applied
                    } else {
                        InterventionResultStatus::Degraded
                    }
                }
            }
            ApplyInterventionParams::Interrupt { target_run_id, .. } => {
                if let Some(route) = self.dependencies.run_routes.helper_route(target_run_id) {
                    self.hold_interrupted_helper(target_run_id, &route).await?;
                } else {
                    canceled = self.interrupt_run(target_run_id).await?;
                }
                InterventionResultStatus::Applied
            }
        };
        Ok(ApplyInterventionResponse {
            status,
            fallback_action: None,
            canceled,
        })
    }
}
