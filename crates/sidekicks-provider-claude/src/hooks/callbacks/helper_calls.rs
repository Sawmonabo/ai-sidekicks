//! The routes of the helper calls the daemon checks before Claude Code runs them: a helper start
//! against the session's posture, a message aimed at a helper against the person's stops and
//! pauses, including messages from a one-turn copy.

use std::sync::{Arc, Mutex};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::run::control::StopTrigger;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::native_helpers::side_question_denial;
use sidekicks_provider::driver::run_control::HelperStopReason;
use sidekicks_provider::driver::session_messages::target_unread_reason;
use sidekicks_provider::port::agent_tree_lookup::AgentTreeLookup;
use sidekicks_provider::port::edit_checkpoint::EditCheckpoint;
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_provider::run::posture::resolve_posture;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;

use super::{
    ClaudeRequestRoute, ClaudeToolCapture, answer_claude_request, hook_agent_id, message_recipient,
    read_hook_input, route_before_tool,
};
use crate::DESCRIPTOR;
use crate::delivery::stream::ClaudeSessionStream;
use crate::hooks::command_capture::ClaudeCommandWindows;
use crate::hooks::edit_checkpoint::keep_copy_then_answer;
use crate::hooks::pause::{ClaudeHookAnswer, ClaudeResumedHelper, ClaudeRunPauses};
use crate::hooks::registration::ClaudeHookCallback;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::inbound::{ClaudeInboundRequestBody, ClaudeInboundRequestId};

/// A side question's copy checks messages against the same stops and pauses as the session.
#[derive(Clone)]
pub(crate) struct ClaudeMessageChecks {
    /// The session's agent tree, once registered.
    pub(crate) agent_tree_lookup: Arc<PortRegistration<Arc<dyn AgentTreeLookup>>>,
    /// Every session's pauses and stopped helpers.
    pub(crate) pauses: Arc<Mutex<ClaudeRunPauses>>,
}

impl ClaudeMessageChecks {
    /// Denies a copy's message if its sender or recipient is stopped or the target is held.
    pub(crate) async fn copy_denial(
        &self,
        session_id: &SessionId,
        body: &ClaudeInboundRequestBody,
    ) -> Option<ClaudeHookAnswer> {
        let ClaudeInboundRequestBody::HookCallback(callback) = body else {
            return None;
        };
        if callback.callback_id.as_deref() != Some(ClaudeHookCallback::PeerSend.id()) {
            return None;
        }
        let input = read_hook_input(callback);
        let to = message_recipient(input.as_ref())?;
        check_message_target(
            self.agent_tree_lookup.port().cloned(),
            &self.pauses,
            session_id,
            hook_agent_id(input.as_ref()).as_deref(),
            &to,
            true,
        )
        .await
    }
}

/// The route of a helper start, the call `request_id` of the helper tool by the helper `agent_id`
/// or the lead, once the session's `posture` is checked: denied, with the refusal's cause in the
/// reason the agent reads, where the posture no longer resolves; otherwise, or where the session
/// holds no posture, answered or held as the pause says. Only a writable root costs a path read,
/// so only Sandboxed reads any; `pauses` is locked only after the read.
pub(crate) async fn route_helper_start(
    posture: Option<&ExecutionPosture>,
    pauses: &Mutex<ClaudeRunPauses>,
    session_id: &SessionId,
    request_id: ClaudeInboundRequestId,
    agent_id: Option<String>,
) -> ClaudeRequestRoute {
    if let Some(posture) = posture
        && let Err(rejection) = resolve_posture(posture).await
    {
        return ClaudeRequestRoute::Answer {
            request_id,
            answer: ClaudeHookAnswer::Deny {
                reason: helper_start_refused_reason(&describe_error(&rejection)),
            },
        };
    }
    route_before_tool(
        &mut lock(pauses),
        session_id,
        request_id,
        agent_id,
        None,
        None,
    )
}

// The reason a refused helper start gives the agent, `cause` saying why the level cannot run.
pub(super) fn helper_start_refused_reason(cause: &str) -> String {
    format!(
        "Not started: this session's permission level cannot run right now, because {cause}. \
         Continue without a helper, or tell the person."
    )
}

// A stop survives process restarts in the target's newest run. Never hold a lock over its read.
async fn check_message_target(
    lookup: Option<Arc<dyn AgentTreeLookup>>,
    pauses: &Mutex<ClaudeRunPauses>,
    session_id: &SessionId,
    agent_id: Option<&str>,
    to: &str,
    is_side_question: bool,
) -> Option<ClaudeHookAnswer> {
    if let Some(answer) = lock(pauses).answer_aimed_call(session_id, agent_id, to) {
        return Some(answer);
    }
    let lookup = lookup?;
    let stored = lookup
        .helper_by_subagent_id(*session_id, DESCRIPTOR.provider_id(), to.to_owned())
        .await;
    match stored {
        Ok(Some(helper)) if matches!(helper.own_run_stop_trigger, Some(StopTrigger::StopAll)) => {
            Some(ClaudeHookAnswer::Deny {
                reason: HelperStopReason::StopAll.sentence(),
            })
        }
        Ok(Some(helper)) if is_side_question => side_question_denial(&helper)
            .map(|reason| ClaudeHookAnswer::Deny { reason })
            .or_else(|| lock(pauses).answer_aimed_call(session_id, agent_id, to)),
        Ok(_) if is_side_question => lock(pauses).answer_aimed_call(session_id, agent_id, to),
        // Session calls check both parties under the same lock as the hold.
        Ok(_) => None,
        Err(error) => Some(ClaudeHookAnswer::Deny {
            reason: target_unread_reason(&describe_error(&*error)),
        }),
    }
}

/// Checks the sender and recipient before the session's pause can hold a message.
pub(crate) async fn route_message_target(
    lookup: Option<Arc<dyn AgentTreeLookup>>,
    pauses: &Mutex<ClaudeRunPauses>,
    session_id: &SessionId,
    request_id: ClaudeInboundRequestId,
    agent_id: Option<String>,
    to: String,
) -> ClaudeRequestRoute {
    match check_message_target(lookup, pauses, session_id, agent_id.as_deref(), &to, false).await {
        Some(answer) => ClaudeRequestRoute::Answer { request_id, answer },
        None => route_before_tool(
            &mut lock(pauses),
            session_id,
            request_id,
            agent_id,
            None,
            Some(to),
        ),
    }
}

/// Return whether any hold was lost. Keep the original order, taking each edit's copy or
/// opening its command window before answering. A message's recipient can be paused or
/// stopped during those waits, so check again immediately before its answer.
pub(crate) async fn answer_released_callbacks(
    (edit_checkpoint, stream): (
        Option<&Arc<dyn EditCheckpoint>>,
        Option<Arc<ClaudeSessionStream>>,
    ),
    command_windows: &ClaudeCommandWindows,
    channel: &dyn ClaudeProcessChannel,
    (session_id, agent_id, pauses): (&SessionId, &str, &Mutex<ClaudeRunPauses>),
    process: ProviderProcessIdentity,
    provider_account_id: &ProviderAccountId,
    resumed: ClaudeResumedHelper,
) -> bool {
    let mut lost = resumed.had_lost_hold;
    for callback in resumed.released {
        if callback.request_id.withdrawn.is_cancelled() {
            lost = true;
            continue;
        }
        let reached = match callback.capture {
            Some(ClaudeToolCapture::Command(target)) => {
                let opening = command_windows.begin_open(*session_id, process, target);
                command_windows
                    .open_then_answer(opening, channel, provider_account_id, callback.request_id)
                    .await
            }
            Some(ClaudeToolCapture::Edit(edit)) => {
                keep_copy_then_answer(
                    edit_checkpoint,
                    channel,
                    provider_account_id,
                    callback.request_id,
                    edit.begin(stream.as_ref().map(|stream| &stream.file_tool_writes)),
                )
                .await
            }
            None => {
                let answer = callback
                    .message_target
                    .as_ref()
                    .and_then(|to| lock(pauses).answer_aimed_call(session_id, Some(agent_id), to))
                    .unwrap_or(callback.answer);
                answer_claude_request(
                    channel,
                    session_id,
                    provider_account_id,
                    callback.request_id,
                    &answer,
                )
                .await
            }
        };
        lost |= !reached;
    }
    lost
}
