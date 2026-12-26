//! The person's verdict on a held plan, written as the answer to the request Claude Code holds
//! open for it: keep and hand-off refuse it with the keep sentence, and build allows it with one
//! move of the session to the build level's own permission mode.

use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::plan_verdict::{
    BuildAuthority, PlanVerdict, PlanVerdictAnswer,
};
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::session_control::permission_level_not_offered;
use sidekicks_std::mutex_lock::lock;
use uuid::Uuid;

use super::PLAN_KEPT_REASON;
use crate::delivery::requests::answers::compose_claude_ask_deny;
use crate::delivery::requests::pending::{UnsentAnswer, write_answer};
use crate::delivery::requests::{ClaudeInboundRequests, ClaudeRequestAnswerError};
use crate::session::permission_level::claude_permission_mode_for;
use crate::session::state::LiveClaudeSession;

impl ClaudeInboundRequests {
    /// Answers the plan request `request_id`, recorded as `admission`, with `verdict` and closes
    /// that recording. Returns `NotHeld` if the request was lost before sending. Fails on
    /// a refused build level, a failed write or delivery that cannot be confirmed.
    pub(crate) async fn answer_held_plan(
        &self,
        live: &LiveClaudeSession,
        request_id: &str,
        admission: Uuid,
        verdict: PlanVerdict,
    ) -> Result<PlanVerdictAnswer, DriverError> {
        let (answer, change) = match &verdict {
            PlanVerdict::Keep {} | PlanVerdict::HandOff {} => {
                (compose_claude_ask_deny(PLAN_KEPT_REASON), None)
            }
            PlanVerdict::Build { authority } => {
                let level = build_level(live, authority).await?;
                let mode = claude_permission_mode_for(Some(level));
                let answer = json!({
                    "behavior": "allow",
                    "updatedPermissions": [{
                        "type": "setMode",
                        "mode": mode,
                        "destination": "session",
                    }],
                });
                (answer, Some(live.permission_mode.begin_send(mode)))
            }
        };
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
                &answer,
                UnsentAnswer::KeepPending,
            )
            .await
        };
        let written = if matches!(verdict, PlanVerdict::HandOff {}) {
            // The hand-off deadline includes earlier work. Let the channel's own bounded
            // write settle the admission even if the hand-off stops waiting first.
            tokio::spawn(write)
                .await
                .map_err(|error| ClaudeRequestAnswerError::WriteCut(std::io::Error::other(error)))?
        } else {
            write.await
        };
        if let Err(ClaudeRequestAnswerError::NotHeld { sent: false, .. }) = written {
            return Ok(PlanVerdictAnswer::NotHeld {});
        }
        written?;
        if let Some(change) = change {
            change.acknowledge();
            lock(&live.settings).session_mode = SessionMode::Build;
        }
        Ok(PlanVerdictAnswer::Answered {
            follow_up_message: None,
        })
    }
}

// A held answer changes this process directly. Independent agents never follow the lead's level.
async fn build_level(
    live: &LiveClaudeSession,
    authority: &BuildAuthority,
) -> Result<PermissionLevel, DriverError> {
    let level = match authority {
        BuildAuthority::Lead { level, check } => {
            if *level == PermissionLevel::Reviewed {
                let check = check
                    .as_ref()
                    .ok_or_else(|| permission_level_not_offered(*level))?;
                live.verify_permission(Some(check)).await?;
            }
            *level
        }
        BuildAuthority::HeldAgent(agent) => lock(&live.settings)
            .execution_posture
            .as_ref()
            .filter(|_| live.agent_id == *agent)
            .ok_or_else(|| session_process_unavailable(live.session_id))?
            .permission_level(),
    };
    if level == PermissionLevel::Reviewed
        && !live
            .offers_reviewed(&live.admitted_provider_account_id())
            .await
    {
        return Err(permission_level_not_offered(level).into());
    }
    Ok(level)
}
