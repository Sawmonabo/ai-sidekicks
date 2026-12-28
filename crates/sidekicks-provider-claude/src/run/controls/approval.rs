//! Deliver a reviewer override only to the lead or helper that requested the action.

use std::sync::Arc;

use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::HelperMessage;
use sidekicks_provider::driver::run_control::{
    DenialOverrideOutcome, OverrideDenialParams, SteerRank,
};
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_std::mutex_lock::lock;

use super::ClaudeRunControls;
use crate::delivery::reviewer::compose_claude_override_sentence;
use crate::run::routes::ClaudeRunRoute;
use crate::run::start::{ClaudeApprovalReceipt, ClaudeNarrationTarget, claude_session_unavailable};
use crate::session::errors::ClaudeSessionUnavailableReason;

impl ClaudeRunControls {
    /// Sends the sentence Claude Code's own `Allow once` sends, which retries nothing itself, to
    /// the run the block was made in: a helper reads it at its next tool call or as it finishes;
    /// the lead's session takes it into its running turn, or as its own run while no run holds its
    /// turn. Fails for a denial the daemon never kept in Claude Code's shape, `NoLiveRun` for a run
    /// apart from the session's process, and as the write or the run's start fails.
    pub(crate) async fn override_denial(
        &self,
        params: &OverrideDenialParams,
    ) -> Result<DenialOverrideOutcome, DriverError> {
        let sentence =
            compose_claude_override_sentence(&params.provider_denial).ok_or_else(|| {
                DriverError::Internal("the denial is not in Claude Code's shape".into())
            })?;
        let unavailable = || {
            DriverError::from(claude_session_unavailable(
                ClaudeSessionUnavailableReason::NoLiveRun,
                params.session_id,
                Some(params.run_id),
            ))
        };
        let live = self.start.live_session(params.session_id)?;
        let (payer, account) = live.account.admission().ok_or_else(unavailable)?;
        if params.account_pin.as_ref().is_some_and(|pin| pin != &payer)
            || params.resume_handle.as_ref() != Some(&live.provider_session_id)
            || params
                .independent
                .as_ref()
                .is_some_and(|owner| owner.agent_id != live.agent_id)
        {
            return Err(unavailable());
        }
        // Mark before the final slot check. An exit before the mark makes that
        // check fail, and an exit afterwards can release the unanswered request.
        (params.bind_recipient)(live.process_identity.spawn_sequence);
        if !self.start.is_live(&live) || live.process_exit.get().is_some() {
            return Err(unavailable());
        }
        let route = self.start.routes.route_of(params.run_id);
        if params.helper_parent.is_some() {
            // The recorded child run and live invocation identify this helper, even
            // if a later turn now owns its enclosing conversation.
            let Some(ClaudeRunRoute::Child(route)) = route else {
                return Err(unavailable());
            };
            let current = self
                .start
                .helper_control(&live, params.run_id, &route)
                .ok_or_else(unavailable)?;
            let mut steers = lock(&self.helper_steers);
            if route.session_id != params.session_id
                || route.is_refused
                || account.upgrade().is_none()
                || !current()
            {
                return Err(unavailable());
            }
            steers.push(
                &route,
                params.run_id,
                [HelperMessage::narration(sentence)],
                SteerRank::NextStep,
            );
            return Ok(DenialOverrideOutcome::Delivered);
        }
        // A conversation root can outlive the turn that recorded its denial.
        if route.is_some_and(|route| {
            !matches!(route,
                ClaudeRunRoute::Lead { session_id, .. } if session_id == params.session_id
            )
        }) {
            return Err(unavailable());
        }
        let text = OutboundText {
            text: sentence,
            origin: OutboundTextOrigin::SystemNarration,
        };
        let receipt = Arc::new(ClaudeApprovalReceipt::default());
        let target = ClaudeNarrationTarget {
            owner: Arc::downgrade(&live),
            account,
            approval: Some(Arc::clone(&receipt)),
        };
        let uuid = mint_uuid_v7().to_string();
        if let Some(owner) = &params.independent {
            if let Some(opening) = &owner.opening {
                let started = self
                    .start
                    .open_approved_turn(&live, owner.run_id, opening, target, &text, uuid)
                    .await;
                return receipt.outcome(started);
            }
            let lead = self
                .start
                .routes
                .lead_run_on(params.session_id)
                .filter(|lead| lead.run_id == owner.run_id && lead.binding_id == owner.binding_id)
                .ok_or_else(unavailable)?;
            return self
                .steer_lead(params.session_id, lead, &text, uuid, Some(target), None)
                .await
                .map(|()| DenialOverrideOutcome::Delivered);
        }
        self.start
            .retry_after_turn_change(params.session_id, || async {
                let started = self
                    .write_to_lead_once(
                        params.session_id,
                        text.clone(),
                        uuid.clone(),
                        Some(target.clone()),
                        None,
                    )
                    .await;
                receipt.outcome(started)
            })
            .await
    }
}
