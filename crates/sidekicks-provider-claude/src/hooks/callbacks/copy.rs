//! Hook responses on one-turn copies, including the notes of a staged review's own channel.

use std::sync::Arc;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::background_work::BackgroundWorkForms;
use sidekicks_provider::process_identity::ProviderProcessIdentity;

use super::helper_calls::ClaudeMessageChecks;
use super::{
    ClaudeToolCapture, RegisteredHook, answer_background_work_check, hook_agent_id, hooked_call_id,
    read_hook_input, read_hooked_capture, read_shell_call,
};
use crate::hooks::command_capture::ClaudeCommandWindows;
use crate::hooks::pause::ClaudeHookAnswer;
use crate::session::transport::inbound::ClaudeInboundRequestBody;

/// Checks a copy's message and shell hooks without taking the live session's command windows.
/// Other requests go through the copy's own permission checks.
pub(crate) async fn answer_copy_hook(
    body: &ClaudeInboundRequestBody,
    session_id: &SessionId,
    message_checks: Option<&ClaudeMessageChecks>,
    shell_lines: &ShellLineReadingBound,
    background_work: &Arc<BackgroundWorkForms>,
    review: Option<(&ClaudeCommandWindows, ProviderProcessIdentity)>,
) -> Option<ClaudeHookAnswer> {
    let ClaudeInboundRequestBody::HookCallback(callback) = body else {
        return None;
    };
    if let Some(checks) = message_checks
        && let Some(denial) = checks.copy_denial(session_id, body).await
    {
        return Some(denial);
    }
    let hook = callback.callback_id.as_deref()?;
    if hook == RegisteredHook::PermissionDenied.id() {
        if let Some((windows, _)) = review {
            let input = read_hook_input(callback);
            let input_id = input
                .as_ref()
                .and_then(|input| input.tool_use_id.as_deref());
            if let Some(id) = hooked_call_id(callback, input_id)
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
        let capture = read_hooked_capture(
            session_id,
            id.as_deref(),
            input.as_ref(),
            hook_agent_id(input.as_ref()).as_deref(),
            true,
        );
        Some((windows, process, capture))
    });
    let call = read_shell_call(input);
    let answer = answer_background_work_check(shell_lines, background_work, call).await;
    if matches!(answer, ClaudeHookAnswer::Pass)
        && let Some((windows, process, Some(ClaudeToolCapture::Command(target)))) = note
    {
        // Only wrapped Bash and Monitor commands pass this check on a review channel.
        let _note = windows.begin_open(*session_id, process, target);
    }
    Some(answer)
}
