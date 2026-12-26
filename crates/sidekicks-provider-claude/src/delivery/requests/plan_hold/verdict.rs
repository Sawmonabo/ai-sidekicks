//! The person's verdict on a held plan, written as the answer to the request Claude Code holds
//! open for it: keep and hand-off refuse it with the keep sentence, and build allows it with one
//! move of the session to the build level's own permission mode.

use std::sync::Arc;

use serde_json::{Value, json};
use sidekicks_provider::driver::contract::plan_verdict::PlanVerdict;
use uuid::Uuid;

use super::PLAN_KEPT_REASON;
use crate::delivery::requests::answers::compose_claude_ask_deny;
use crate::delivery::requests::pending::{UnsentAnswer, write_answer};
use crate::delivery::requests::{ClaudeInboundRequests, ClaudeRequestAnswerError};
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
        admission: Uuid,
        verdict: PlanVerdict,
    ) -> Result<(), ClaudeRequestAnswerError> {
        let tables = Arc::clone(&self.tables);
        let channel = Arc::clone(&live.channel);
        let session_id = live.session_id;
        let request_id = request_id.to_owned();
        let write = async move {
            write_answer(
                &tables,
                &*channel,
                session_id,
                &request_id,
                admission,
                &compose_plan_verdict_answer(verdict),
                UnsentAnswer::KeepPending,
            )
            .await
        };
        if !matches!(verdict, PlanVerdict::HandOff {}) {
            return write.await;
        }
        // The hand-off deadline includes earlier work. Let the channel's own bounded
        // write settle the admission even if the hand-off stops waiting first.
        tokio::spawn(write)
            .await
            .map_err(|error| ClaudeRequestAnswerError::WriteCut(std::io::Error::other(error)))?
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
