//! Hook responses on one-turn copies, including the notes of a staged review's own channel.

use std::collections::HashMap;
use std::sync::Arc;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::background_work::BackgroundWorkForms;
use sidekicks_provider::driver::run_control::{HelperOpening, NativeHelperStart};
use sidekicks_provider::process_identity::ProviderProcessIdentity;

use super::helper_calls::ClaudeMessageChecks;
use super::{
    RegisteredHook, answer_background_work_check, hook_agent_id, hooked_call_id, read_hook_input,
    read_hooked_command, read_shell_call,
};
use crate::event_normalizer::ClaudeSubagentSignal;
use crate::hooks::command_capture::ClaudeCommandWindows;
use crate::hooks::pause::ClaudeHookAnswer;
use crate::session::transport::declarations::ClaudeInboundFrameObservation;
use crate::session::transport::inbound::ClaudeInboundRequestBody;

/// A one-turn process has no durable helper rows. Keep each admitted call
/// until its own refusal, terminal result or process teardown.
pub(crate) struct CopyHelpers<'a> {
    checks: Option<&'a ClaudeMessageChecks>,
    ultracode: bool,
    openings: HashMap<String, CopyHelper>,
}

struct CopyHelper {
    task_id: Option<String>,
    _place: Box<dyn HelperOpening>,
}

impl<'a> CopyHelpers<'a> {
    /// Use the settings read from this launch, including its native exemption.
    pub(crate) fn new(checks: Option<&'a ClaudeMessageChecks>, ultracode: bool) -> Self {
        Self {
            checks,
            ultracode,
            openings: HashMap::new(),
        }
    }

    /// A withdrawn pre-tool answer did not grant a place to a running task.
    pub(crate) fn withdraw(&mut self, body: &ClaudeInboundRequestBody) {
        if let ClaudeInboundRequestBody::HookCallback(callback) = body
            && callback.callback_id.as_deref() == Some(RegisteredHook::PauseBeforeTool.id())
            && let Some(input) = read_hook_input(callback)
            && super::is_helper_tool_call(Some(&input))
            && let Some(call) = hooked_call_id(callback, input.tool_use_id.as_deref())
        {
            self.openings.remove(&call);
        }
    }

    /// A background launch's tool result does not end its task.
    pub(crate) fn observe(&mut self, frame: &ClaudeInboundFrameObservation) {
        if self.openings.is_empty() {
            return;
        }
        if let Some(id) = &frame.completed_helper_id {
            for call in &frame.answered_call_ids {
                self.openings.remove(call);
            }
            self.openings
                .retain(|_, entry| entry.task_id.as_ref() != Some(id));
        }
        let Some(task) = &frame.subagent_lifecycle else {
            return;
        };
        match task.signal {
            ClaudeSubagentSignal::SubagentStart => {
                if let Some(call) = &task.parent_tool_use_id
                    && let Some(entry) = self.openings.get_mut(call)
                {
                    entry.task_id = Some(task.subagent_id.clone());
                }
            }
            ClaudeSubagentSignal::SubagentStop => {
                self.openings.retain(|id, entry| {
                    entry.task_id.as_ref().map_or_else(
                        || task.parent_tool_use_id.as_ref() != Some(id),
                        |known| known != &task.subagent_id,
                    )
                });
            }
        }
    }
}

/// Checks a copy's message and shell hooks without taking the live session's command windows.
/// Other requests go through the copy's own permission checks.
pub(crate) async fn answer_copy_hook(
    body: &ClaudeInboundRequestBody,
    session_id: &SessionId,
    helpers: &mut CopyHelpers<'_>,
    shell_lines: &ShellLineReadingBound,
    background_work: &Arc<BackgroundWorkForms>,
    review: Option<(&ClaudeCommandWindows, ProviderProcessIdentity)>,
) -> Option<ClaudeHookAnswer> {
    // The one-turn owner always denies interactive asks. Release the reservation
    // for that call without waiting for a second permission callback.
    if let ClaudeInboundRequestBody::CanUseTool(ask) = body
        && let Some(call) = &ask.tool_use_id
    {
        helpers.openings.remove(call);
    }
    let ClaudeInboundRequestBody::HookCallback(callback) = body else {
        return None;
    };
    if let Some(checks) = helpers.checks
        && let Some(denial) = checks.copy_denial(session_id, body).await
    {
        return Some(denial);
    }
    let hook = callback.callback_id.as_deref()?;
    if hook == RegisteredHook::PauseBeforeTool.id()
        && let Some(gate) = helpers
            .checks
            .and_then(|checks| checks.bindings.helper_admission())
    {
        let input = read_hook_input(callback);
        if super::is_helper_tool_call(input.as_ref()) {
            let Some(call) = hooked_call_id(callback, input.as_ref()?.tool_use_id.as_deref())
            else {
                return Some(ClaudeHookAnswer::Deny {
                    reason: "Claude Code didn’t identify this helper call.".to_owned(),
                });
            };
            match gate
                .reserve_helper(NativeHelperStart {
                    session_id: *session_id,
                    parent: None,
                    call_id: call.clone(),
                    recipient: None,
                    exempt_from_parallel_limit: helpers.ultracode,
                })
                .await
            {
                Ok(Some(place)) => {
                    helpers.openings.insert(
                        call,
                        CopyHelper {
                            task_id: None,
                            _place: place,
                        },
                    );
                }
                Ok(None) => {}
                Err(error) => {
                    return Some(ClaudeHookAnswer::Deny {
                        reason: error.message,
                    });
                }
            }
            return Some(ClaudeHookAnswer::Pass);
        }
    }
    if hook == RegisteredHook::PermissionDenied.id()
        || hook == RegisteredHook::HelperCallFailed.id()
    {
        let input = read_hook_input(callback);
        let input_id = input
            .as_ref()
            .and_then(|input| input.tool_use_id.as_deref());
        if let Some(id) = hooked_call_id(callback, input_id) {
            helpers.openings.remove(&id);
            if hook == RegisteredHook::PermissionDenied.id()
                && let Some((windows, _)) = review
                && let Some(closing) = windows.take_unrun(*session_id, &id)
            {
                windows.close(closing);
            }
        }
        return Some(ClaudeHookAnswer::Pass);
    }
    if hook != RegisteredHook::BackgroundWork.id() {
        return None;
    }
    let input = read_hook_input(callback);
    let note = review.and_then(|(windows, process)| {
        let id = hooked_call_id(callback, input.as_ref()?.tool_use_id.as_deref());
        let capture = read_hooked_command(
            session_id,
            id.as_deref(),
            input.as_ref()?,
            hook_agent_id(input.as_ref()).as_deref(),
            true,
        );
        Some((windows, process, capture))
    });
    let call = read_shell_call(input);
    let answer = answer_background_work_check(shell_lines, background_work, call).await;
    if matches!(answer, ClaudeHookAnswer::Pass)
        && let Some((windows, process, Some(target))) = note
    {
        // Only wrapped Bash and Monitor commands pass this check on a review channel.
        let _note = windows.begin_open(*session_id, process, target);
    }
    Some(answer)
}
