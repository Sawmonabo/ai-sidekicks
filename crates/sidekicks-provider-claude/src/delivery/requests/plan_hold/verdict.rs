//! The person's verdict on a held plan, written as the answer to the request Claude Code holds
//! open for it: keep and hand-off refuse it with the keep sentence, and build allows it with one
//! move of the session to the build level's own permission mode.

use serde_json::{Value, json};
use sidekicks_provider::driver::contract::plan_verdict::PlanVerdict;

use super::PLAN_KEPT_REASON;
use crate::delivery::requests::answers::compose_claude_ask_deny;
use crate::delivery::requests::{ClaudeInboundRequests, ClaudeRequestAnswerError, write_answer};
use crate::session::permission_level::claude_permission_mode_for;
use crate::session::state::LiveClaudeSession;

impl ClaudeInboundRequests {
    /// Answers the plan request `request_id`, recorded as `admission`, with `verdict` and closes
    /// that recording. Fails on withdrawal or replacement. An unsent answer leaves the
    /// recording open unless Claude Code withdrew it.
    pub(crate) async fn answer_held_plan(
        &self,
        live: &LiveClaudeSession,
        request_id: &str,
        admission: u64,
        verdict: PlanVerdict,
    ) -> Result<(), ClaudeRequestAnswerError> {
        write_answer(
            &self.tables,
            &*live.channel,
            live.session_id,
            request_id,
            admission,
            &compose_plan_verdict_answer(verdict),
        )
        .await
    }
}

// The answer Claude Code reads for `verdict`.
fn compose_plan_verdict_answer(verdict: PlanVerdict) -> Value {
    match verdict {
        PlanVerdict::Keep {} | PlanVerdict::HandOff {} => compose_claude_ask_deny(PLAN_KEPT_REASON),
        PlanVerdict::Build { level } => json!({
            "behavior": "allow",
            "updatedPermissions": [{
                "type": "setMode",
                "mode": claude_permission_mode_for(Some(level)),
                "destination": "session",
            }],
        }),
    }
}
