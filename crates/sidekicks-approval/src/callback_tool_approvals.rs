//! The approval seam the callback-tool host asks before it runs one of the app's own tools. Each
//! tool is gated as it was declared:
//!
//! - A read tool runs as the session's own call at every level.
//! - A tool that acts, such as messaging another session or driving the browser, is gated by the
//!   calling run's level: at a level that asks, the person's card, and at Sandboxed and
//!   YOLO no level card. New cross-provider destinations and overrides require
//!   their own user choice even when the level does not ask.
//! - A shared terminal is outside the provider process. Its command is checked separately,
//!   even where the provider already approved the tool.
//! - A workflow change takes that same gate first. Once the tool resolves its target, the
//!   workflow policy checks the exact action under the asking run's posture.
//!
//! A workflow step's action takes the same card under the step's own level. A decline
//! reaches the step with its words and its instant, apart from a refusal.
//!
//! The provider covers an acting call only at the permission level it actually applied.
//! A tool with no declared gate is refused, so no tool runs unadjudicated.

use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_agent::tools::gate::CallbackToolGate;
use sidekicks_agent::tools::shell::{self, ShellWaitArguments};
use sidekicks_contracts::approval::ApprovalDecision;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::terminal::TerminalDirection;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::callback_tools::host::{
    CallbackToolApprovalBasis, CallbackToolApprovalOutcome, CallbackToolApprovalSeam,
    CallbackToolDecision, CallbackToolPortError,
};
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackToolStanding};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::port::permission_ask::DECLINED_REFUSAL;
use sidekicks_provider::run::posture::{SharedShellAccess, ShellPermission};
use sidekicks_workflow::engine::ports::AdmissionOutcome;
use sidekicks_workflow::runs::step_action::{
    StepActionApproval, StepActionCheck, StepActionVerdict,
};

use crate::permission_check::{PermissionCheck, ToolCallVerdict, WorkflowActionVerdict};
use crate::service::{RaisedCard, RaisedRequestSettlement};

/// What the agent reads when its call names a tool no gate was declared for.
pub(crate) const UNGATED_TOOL_REFUSAL: &str = "This tool has no approval gate, so it does not run.";

/// What the agent reads when the call's card ended unanswered with its run or its session.
pub(crate) const CANCELED_REFUSAL: &str =
    "This call's approval ended unanswered, so it did not run.";

/// What a workflow step reads when its action's card ended unanswered with its run or session.
pub(crate) const CANCELED_STEP_REFUSAL: &str =
    "This step's approval ended unanswered, so its action did not run.";

/// Why the seam could not adjudicate a call, which the host answers `denied`.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CallbackToolApprovalError {
    /// The daemon stopped before the call's card settled.
    #[error("the daemon stopped before the call's approval settled")]
    Stopped,
}

/// The callback-tool host's approval seam, over the permission check and the gate each of the
/// app's own tools was declared with.
pub struct CallbackToolApprovals {
    /// Decides the level's gate and the rules on a workflow or run.
    check: Arc<PermissionCheck>,
    /// Whose descriptor says whether a provider asks before the app's tools itself.
    providers: Arc<ProviderRegistry>,
    /// Each tool's gate by its name.
    gates_by_tool: HashMap<String, CallbackToolGate>,
}

impl CallbackToolApprovals {
    /// The seam over `check`, reading each provider's facts from `providers`, gating each tool as
    /// `gates_by_tool` declares it.
    pub fn new(
        check: Arc<PermissionCheck>,
        providers: Arc<ProviderRegistry>,
        gates_by_tool: HashMap<String, CallbackToolGate>,
    ) -> Self {
        Self {
            check,
            providers,
            gates_by_tool,
        }
    }

    /// Checks the concrete target of a workflow tool once the call has passed the level gate.
    /// Returns the reason if denied, or an error if the policy context could not be read.
    pub async fn check_workflow_action(
        &self,
        action: sidekicks_policy::workflow_start::WorkflowAction,
        run: sidekicks_contracts::run::id::RunId,
    ) -> Result<Option<&'static str>, CallbackToolPortError> {
        Ok(match self.check.check_workflow_action(action, run).await? {
            WorkflowActionVerdict::Allowed => None,
            WorkflowActionVerdict::Denied { refusal } => Some(refusal),
        })
    }

    async fn adjudicate(
        &self,
        invocation: &CallbackToolInvocation,
        provider: &ProviderId,
    ) -> Result<CallbackToolDecision, CallbackToolPortError> {
        use CallbackToolDecision::Ordinary;
        if invocation.browser.is_some() {
            return self.apply_level(invocation, provider).await;
        }
        let Some(gate) = self.gates_by_tool.get(invocation.tool_name.as_str()) else {
            return Ok(Ordinary(deny_by_policy(UNGATED_TOOL_REFUSAL)));
        };
        match gate {
            CallbackToolGate::Read => Ok(Ordinary(CallbackToolApprovalOutcome::Allow {
                basis: CallbackToolApprovalBasis::Policy,
            })),
            CallbackToolGate::Level => self.apply_level(invocation, provider).await,
            CallbackToolGate::SharedShell => {
                let refused = || Ordinary(deny_by_policy(SharedShellAccess::REFUSAL));
                let Some(standing) = invocation
                    .standing
                    .as_ref()
                    .filter(|held| held.is_current())
                else {
                    return Ok(refused());
                };
                let Some(pending) = self.check.capture_tool_access(invocation) else {
                    return Ok(refused());
                };
                let standing = self
                    .check
                    .shell_standing(standing.clone().under(pending.clone()));
                if invocation.terminal.is_some() || !standing.is_current() {
                    return Ok(refused());
                }
                let permission = if invocation.tool_name.as_str() == shell::WAIT {
                    let Ok(args) = serde_json::from_value::<ShellWaitArguments>(
                        serde_json::Value::Object(invocation.arguments.clone()),
                    ) else {
                        return Ok(refused());
                    };
                    // This is a claim to a previous grant. Only the original
                    // command owner can verify and consume its issued handle.
                    ShellPermission::Collect(args.command_id)
                } else {
                    let (verdict, command) = self
                        .check
                        .check_shared_shell(invocation, provider, pending.level(), &standing)
                        .await?;
                    let (outcome, terminal) = match verdict {
                        ToolCallVerdict::Settled(outcome) => (outcome, None),
                        ToolCallVerdict::CardRaised(card) => {
                            self.settle_card(card, &standing, true).await?
                        }
                    };
                    if !matches!(
                        outcome,
                        CallbackToolApprovalOutcome::Allow {
                            basis: CallbackToolApprovalBasis::UserGrant
                        }
                    ) {
                        return Ok(Ordinary(outcome));
                    }
                    let Some(terminal) = terminal else {
                        return Ok(refused());
                    };
                    ShellPermission::Directed { terminal, command }
                };
                Ok(pending
                    .authorize_shell(CallbackToolApprovalBasis::UserGrant, standing, permission)
                    .map_or_else(refused, CallbackToolDecision::Shell))
            }
        }
    }

    // A terminal has no hosted run. Its bridge admits only providers that ask
    // themselves. Every hosted action requires the original run's own grant.
    async fn apply_level(
        &self,
        invocation: &CallbackToolInvocation,
        provider: &ProviderId,
    ) -> Result<CallbackToolDecision, CallbackToolPortError> {
        use CallbackToolDecision::Ordinary;
        let asks = self.providers.descriptor(provider)?.callback_tools_asked;
        if let Some(terminal) = &invocation.terminal {
            return Ok(Ordinary(if asks && &terminal.provider == provider {
                CallbackToolApprovalOutcome::Allow {
                    basis: CallbackToolApprovalBasis::Policy,
                }
            } else {
                deny_by_policy(UNGATED_TOOL_REFUSAL)
            }));
        }
        let Some(standing) = invocation
            .standing
            .as_ref()
            .filter(|held| held.is_current())
        else {
            return Ok(Ordinary(deny_by_policy(CallbackToolStanding::REFUSAL)));
        };
        let Some(access) = self.check.capture_tool_access(invocation) else {
            return Ok(Ordinary(deny_by_policy(
                crate::permission_check::NO_LEVEL_REFUSAL,
            )));
        };
        let mut standing = standing.clone().under(access.clone());
        let covered = standing.provider_level.filter(|_| asks);
        let outcome = match self
            .check
            .check_tool_call(
                invocation,
                &access,
                covered,
                &mut standing,
                provider,
                &self.providers,
            )
            .await?
        {
            ToolCallVerdict::Settled(outcome) => outcome,
            ToolCallVerdict::CardRaised(card) => self.settle_card(card, &standing, false).await?.0,
        };
        Ok(match outcome {
            CallbackToolApprovalOutcome::Allow { basis } => CallbackToolDecision::Acting {
                basis,
                standing: Box::new(standing),
            },
            denied @ CallbackToolApprovalOutcome::Deny { .. } => Ordinary(denied),
        })
    }

    // Keep the wait armed through withdrawal. Only non-terminal cards can
    // be reclaimed by a retry after a disconnect.
    async fn settle_card(
        &self,
        card: RaisedCard,
        standing: &CallbackToolStanding,
        terminal: bool,
    ) -> Result<(CallbackToolApprovalOutcome, Option<TerminalDirection>), CallbackToolPortError>
    {
        let id = card.approval_request_id;
        let answer = card.settled.settled();
        tokio::pin!(answer);
        tokio::select! {
            biased;
            withdrawn = standing.end_of_wait() => {
                if terminal || withdrawn {
                    self.check.approvals().withdraw(id).await?;
                }
                Ok((deny_by_policy(CANCELED_REFUSAL), None))
            }
            result = &mut answer => Ok(match result {
                RaisedRequestSettlement::Approved(choice) =>
                    (decided_outcome(ApprovalDecision::Approved, None), choice),
                RaisedRequestSettlement::Rejected { decline_reason, .. } =>
                    (decided_outcome(ApprovalDecision::Rejected, decline_reason), None),
                RaisedRequestSettlement::Canceled => (deny_by_policy(CANCELED_REFUSAL), None),
                RaisedRequestSettlement::Stopped => {
                    return Err(CallbackToolApprovalError::Stopped.into());
                }
            }),
        }
    }

    // A step's action as the check settles it, or as the person answers its card.
    async fn decide_step_action(
        &self,
        check: StepActionCheck,
    ) -> Result<StepActionVerdict, Box<dyn Error + Send + Sync>> {
        let cancel = check.cancel.clone();
        let admission = check.admission.clone();
        match self.check.check_step_action(check).await? {
            ToolCallVerdict::Settled(CallbackToolApprovalOutcome::Allow { .. }) => {
                Ok(StepActionVerdict::Allowed)
            }
            ToolCallVerdict::Settled(CallbackToolApprovalOutcome::Deny { reason, .. }) => {
                Ok(StepActionVerdict::Refused { reason })
            }
            ToolCallVerdict::CardRaised(card) => {
                let id = card.approval_request_id;
                if let Some(ticket) = &admission
                    && let Err(error) = ticket.park()
                {
                    self.check.approvals().withdraw(id).await?;
                    return Err(error);
                }
                let answer = answer_of(card);
                tokio::pin!(answer);
                let verdict = tokio::select! {
                    result = &mut answer => result?,
                    () = cancel.cancelled() => {
                        self.check.approvals().withdraw(id).await?;
                        answer.await?
                    }
                };
                if let Some(ticket) = admission
                    && verdict == StepActionVerdict::Allowed
                {
                    ticket.resume()?;
                    let mut admitted = ticket.admitted();
                    let outcome = tokio::select! {
                        () = cancel.cancelled() => AdmissionOutcome::Withdrawn,
                        status = admitted.wait_for(Option::is_some) => status?.expect("the ticket answered"),
                    };
                    if outcome == AdmissionOutcome::Withdrawn {
                        return Ok(StepActionVerdict::Refused {
                            reason: CANCELED_STEP_REFUSAL.to_owned(),
                        });
                    }
                }
                Ok(verdict)
            }
        }
    }
}

/// What a call reads of the person's `decision` on the daemon's own card: approved runs, and
/// declined carries the words they typed, `decline_reason`, where they typed any.
pub(crate) fn decided_outcome(
    decision: ApprovalDecision,
    decline_reason: Option<NonEmptyText>,
) -> CallbackToolApprovalOutcome {
    match decision {
        ApprovalDecision::Approved => CallbackToolApprovalOutcome::Allow {
            basis: CallbackToolApprovalBasis::UserGrant,
        },
        ApprovalDecision::Rejected => CallbackToolApprovalOutcome::Deny {
            basis: CallbackToolApprovalBasis::UserRefusal,
            reason: decline_reason.map_or_else(
                || DECLINED_REFUSAL.to_owned(),
                |words| words.as_str().to_owned(),
            ),
        },
    }
}

impl StepActionApproval for CallbackToolApprovals {
    /// Decides a workflow step's action, waiting on the person's answer where the run's level
    /// asks: allowed, declined on its card with the person's words and the decline's instant, or
    /// refused with what the step reads. Fails when the daemon stops before the card settles.
    fn check_step_action(
        &self,
        check: StepActionCheck,
    ) -> BoxFuture<'_, Result<StepActionVerdict, Box<dyn Error + Send + Sync>>> {
        Box::pin(self.decide_step_action(check))
    }
}

impl CallbackToolApprovalSeam for CallbackToolApprovals {
    fn evaluate<'a>(
        &'a self,
        invocation: &'a CallbackToolInvocation,
        provider: &'a ProviderId,
    ) -> BoxFuture<'a, Result<CallbackToolDecision, CallbackToolPortError>> {
        Box::pin(self.adjudicate(invocation, provider))
    }
}

// The person's answer on the daemon's own card, for a step's card and an agent tool's alike, in
// the step's verdict, which `settle_card` maps onto an agent's call: approved runs, declined
// carries the words they typed and the decline's instant, and a card that ended with its run or
// session refuses in a step's words. Fails when the daemon stops before the card settles.
async fn answer_of(card: RaisedCard) -> Result<StepActionVerdict, CallbackToolApprovalError> {
    match card.settled.settled().await {
        RaisedRequestSettlement::Approved(_) => Ok(StepActionVerdict::Allowed),
        RaisedRequestSettlement::Rejected {
            decline_reason,
            resolved_at,
        } => Ok(StepActionVerdict::Declined {
            words: decline_reason,
            at: resolved_at,
        }),
        RaisedRequestSettlement::Canceled => Ok(StepActionVerdict::Refused {
            reason: CANCELED_STEP_REFUSAL.to_owned(),
        }),
        RaisedRequestSettlement::Stopped => Err(CallbackToolApprovalError::Stopped),
    }
}

/// A refusal before the call can open a card or reach its executor.
pub(crate) fn deny_by_policy(reason: &str) -> CallbackToolApprovalOutcome {
    CallbackToolApprovalOutcome::Deny {
        basis: CallbackToolApprovalBasis::Policy,
        reason: reason.to_owned(),
    }
}

#[cfg(test)]
mod tests;
