//! Deliver a reviewer override only to the lead or helper that requested the action.

use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::HelperMessage;
use sidekicks_provider::driver::run_control::{OverrideDenialParams, SteerRank};
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_std::mutex_lock::lock;

use super::ClaudeRunControls;
use crate::delivery::reviewer::compose_claude_override_sentence;
use crate::run::routes::ClaudeRunRoute;
use crate::run::start::claude_session_unavailable;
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
    ) -> Result<(), DriverError> {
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
        let route = self.start.routes.route_of(params.run_id);
        if let Some(parent) = params.parent_run_id {
            let Some(ClaudeRunRoute::Child(route)) = route else {
                return Err(unavailable());
            };
            let live = self.start.live_session(params.session_id)?;
            let current = self
                .start
                .helper_control(&live, params.run_id, &route)
                .ok_or_else(unavailable)?;
            let mut steers = lock(&self.helper_steers);
            if route.parent_run_id != parent || route.is_refused || !current() {
                return Err(unavailable());
            }
            steers.push(
                &route,
                params.run_id,
                [HelperMessage::narration(sentence)],
                SteerRank::NextStep,
            );
            return Ok(());
        }
        // Only a recorded lead can outlive its run and still reach the session.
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
        self.write_to_lead(params.session_id, text, mint_uuid_v7().to_string(), None)
            .await
    }
}
