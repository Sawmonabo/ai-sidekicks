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

use futures::future::BoxFuture;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageText, QueueItemId};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::RunOpeningItem;
use sidekicks_provider::driver::run_control::{
    ApplyInterventionParams, ApplyInterventionResponse, InterruptRunRequest,
    InterventionResultStatus, PickedSkill,
};

/// One steer, as handed to the runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexSteerRunRequest {
    /// The run the message goes to.
    pub(crate) run_id: RunId,
    /// The message's words; blank on a message of files alone.
    pub(crate) content: MessageText,
    /// The skills picked for the message, in the order picked.
    pub(crate) skills: Vec<PickedSkill>,
    /// The message's staged files, in staging order.
    pub(crate) attachments: Vec<ArtifactId>,
    /// Pins the steer to a turn; `None` means the live turn, reported back as `targeted_turn_id`.
    pub(crate) expected_turn_id: Option<String>,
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

/// The provider operations the dispatcher routes onto. Each fails with the driver's error on a
/// transport, run-state or file-binding failure.
pub(crate) trait CodexInterventionRuntime: Send + Sync {
    /// Sends one steer into the running turn and answers what Codex acknowledged.
    fn steer_run(
        &self,
        request: CodexSteerRunRequest,
    ) -> BoxFuture<'_, Result<CodexSteerAcknowledgment, DriverError>>;

    /// Interrupts one run's turn and answers the steers Codex dropped unechoed, in send order.
    fn interrupt_run(
        &self,
        params: InterruptRunRequest,
    ) -> BoxFuture<'_, Result<Vec<QueueItemId>, DriverError>>;
}

/// Routes normalized interventions onto Codex's native operations.
pub(crate) struct CodexInterventionDispatcher {
    runtime: Arc<dyn CodexInterventionRuntime>,
}

impl CodexInterventionDispatcher {
    /// A dispatcher over `runtime`.
    pub(crate) fn new(runtime: Arc<dyn CodexInterventionRuntime>) -> Self {
        Self { runtime }
    }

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
                let acknowledgment = self
                    .runtime
                    .steer_run(CodexSteerRunRequest {
                        run_id: target_run_id,
                        content,
                        skills,
                        attachments,
                        expected_turn_id: payload.expected_turn_id,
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
            ApplyInterventionParams::Interrupt {
                target_run_id,
                payload,
                expected_run_version: _,
                client_idempotency_key: _,
            } => {
                canceled = self
                    .runtime
                    .interrupt_run(InterruptRunRequest {
                        run_id: target_run_id,
                        reason: payload.reason,
                    })
                    .await?;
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
