//! Return the plan after compaction and the recipient's local transcript path at a lead prompt.

use std::error::Error;
use std::sync::Arc;

use serde::Deserialize;
use sidekicks_provider::lenient_object;
use sidekicks_provider::port::plan::{HandOffPlan, PlanPort};

use super::callbacks::{ClaudeRequestRoute, answer_claude_request};
use super::pause::ClaudeHookAnswer;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::inbound::{ClaudeHookCallback, ClaudeInboundRequestId, read_object};

const SESSION_START: &str = "SessionStart";
const USER_PROMPT: &str = "UserPromptSubmit";

// A callback id alone does not identify the hook's source or the conversation it runs in.
#[derive(Deserialize)]
struct PlanInput {
    hook_event_name: String,
    source: Option<String>,
    session_id: String,
    agent_id: Option<String>,
    tool_use_id: Option<String>,
}

lenient_object!(PlanInput);

#[derive(Debug)]
enum PlanHook {
    Compact,
    Prompt,
}

impl PlanInput {
    fn hook(&self) -> Option<PlanHook> {
        match self.hook_event_name.as_str() {
            SESSION_START if self.source.as_deref() == Some("compact") => Some(PlanHook::Compact),
            USER_PROMPT => Some(PlanHook::Prompt),
            _ => None,
        }
    }
}

/// A plan callback on the main thread of a particular Claude Code conversation.
#[derive(Debug)]
pub(crate) struct ClaudePlanRequest {
    request_id: ClaudeInboundRequestId,
    conversation: String,
    hook: PlanHook,
}

impl ClaudePlanRequest {
    /// Only the lead can receive the transcript path. Only a compact start gets the plan.
    pub(super) fn route(
        request_id: ClaudeInboundRequestId,
        callback: &ClaudeHookCallback,
    ) -> ClaudeRequestRoute {
        if callback.tool_use_id.is_none()
            && let Some(payload) = &callback.input
            && let Some(input) = read_object::<PlanInput>(payload.get())
            && input.agent_id.is_none()
            && input.tool_use_id.is_none()
            && let Some(hook) = input.hook()
        {
            return ClaudeRequestRoute::ResupplyPlan(Self {
                request_id,
                conversation: input.session_id,
                hook,
            });
        }
        ClaudeRequestRoute::Answer {
            request_id,
            answer: ClaudeHookAnswer::Pass,
        }
    }

    /// A retired channel gets no context. Read the plan anew on compact and keep
    /// its answer exact. The first prompt of that context gets the path separately.
    pub(crate) async fn answer(
        self,
        live: &LiveClaudeSession,
        plans: Option<&Arc<dyn PlanPort>>,
        sent_transcript_path: &mut bool,
        authorized: impl Fn() -> bool,
    ) {
        let session_id = live.session_id;
        let current = || authorized() && !self.request_id.withdrawn.is_cancelled();
        let mut answer = ClaudeHookAnswer::Pass;
        if let Some(plans) = plans
            && live.provider_session_id == self.conversation
            && current()
        {
            match self.hook {
                PlanHook::Prompt => {
                    if !*sent_transcript_path
                        && let Some(path) = &live.spawn_bound_legs.planning_transcript
                    {
                        answer = ClaudeHookAnswer::AddContext {
                            hook_event_name: USER_PROMPT,
                            context: path.context().to_owned(),
                        };
                    }
                }
                PlanHook::Compact => {
                    match plans
                        .read_hand_off_plan(session_id, crate::DESCRIPTOR.provider_id())
                        .await
                    {
                        Ok(Some(HandOffPlan::Ready(context))) if current() => {
                            *sent_transcript_path = false;
                            answer = ClaudeHookAnswer::AddContext {
                                hook_event_name: SESSION_START,
                                context,
                            };
                        }
                        Ok(_) => {}
                        Err(error) => {
                            tracing::warn!(
                                %session_id,
                                error = &*error as &(dyn Error + 'static),
                                "could not read the hand-off plan after compaction"
                            );
                        }
                    }
                }
            }
        }
        let sent = answer_claude_request(
            &*live.channel,
            &session_id,
            &live.admitted_provider_account_id(),
            self.request_id,
            &answer,
        )
        .await;
        if sent
            && matches!(self.hook, PlanHook::Prompt)
            && matches!(answer, ClaudeHookAnswer::AddContext { .. })
        {
            *sent_transcript_path = true;
        }
    }
}
