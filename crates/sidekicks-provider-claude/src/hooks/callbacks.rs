//! Routes each request a live Claude Code process sends: the daemon's own pause, helper-start,
//! message-target, send and background-work hooks are answered here, the
//! pre-tool hook of a call that changes a file only once its file's copy is kept, that of a command
//! that runs with no wrapper only once its window is open and that of a shell call the wrapper runs
//! once the call is noted, the post-tool hooks of a command with no wrapper close its window, and
//! every other request (tool asks, dialogs, the question hook, a reviewer's block, a turn end's job
//! list) goes on to the event side, which answers it or leaves it pending at the provider.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::MessageContent;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::background_work::{BackgroundWorkForms, refuse_shell_command};
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, bound_diagnostic_token, emit_driver_diagnostic,
};
use sidekicks_provider::driver::native_helpers::HelperMessages;
use sidekicks_provider::lenient_json::{LenientElement, read_is_non_empty_text, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_provider::port::edit_checkpoint::{EditCaller, EditCheckpoint};
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_std::error_description::describe_error;

use crate::DESCRIPTOR;
use crate::delivery::stream::ClaudeSessionStream;
use crate::hooks::command_capture::{
    CLAUDE_BASH_TOOLS, CLAUDE_MONITOR_TOOL_NAME, ClaudeCommandEnd, ClaudeCommandTarget,
    ClaudeCommandWindows, read_claude_command_target,
};
use crate::hooks::edit_checkpoint::{ClaudeEdit, keep_copy_then_answer, read_claude_edit};
use crate::hooks::helper_steers::ClaudeHelperSteers;
use crate::hooks::pause::{
    ClaudeHookAnswer, ClaudePauseAnswer, ClaudeReleasedCallback, ClaudeRunPauses,
};
use crate::hooks::plan_resupply::ClaudePlanRequest;
use crate::hooks::registration::{
    CLAUDE_HELPER_TOOL_NAME, CLAUDE_MESSAGE_TOOL_NAME, ClaudeHookCallback as RegisteredHook,
};
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::inbound::{
    ClaudeHookCallback, ClaudeInboundRequestBody, ClaudeInboundRequestEvent, ClaudeInboundRequestId,
};
use crate::session::transport::user_message::{ClaudeWriteAttempt, ClaudeWriteDelivery};
use crate::tools::ClaudeAgentTools;

mod copy;
pub(crate) mod helper_calls;

pub(crate) use copy::answer_copy_hook;

// The subagent type Claude Code starts on the caller's own model and effort, whatever its call
// names.
const CLAUDE_FORK_SUBAGENT_TYPE: &str = "fork";

/// Where one request a process sent goes.
#[derive(Debug)]
pub(crate) enum ClaudeRequestRoute {
    /// Check the current destination before returning a plan after compaction.
    ResupplyPlan(ClaudePlanRequest),
    /// Answer it now.
    Answer {
        /// The request's id.
        request_id: ClaudeInboundRequestId,
        /// The answer.
        answer: ClaudeHookAnswer,
    },
    /// The lead can read outstanding delivery notes as additional context.
    DeliveryNotes {
        /// The waiting hook's request.
        request_id: ClaudeInboundRequestId,
        /// The hook name Claude Code expects in the answer.
        hook_event_name: &'static str,
    },
    /// Answer a helper with the waiting words, keeping their ids until the write succeeds.
    HelperMessages {
        /// The waiting hook's request.
        request_id: ClaudeInboundRequestId,
        /// The words to deliver at the tool boundary or the helper's stop.
        answer: ClaudeHookAnswer,
        /// The queued messages to mark as taken once the write succeeds.
        messages: HelperMessages,
    },
    /// Leave it unanswered until the caller continues.
    Held {
        /// The helper a pause holds, or `None` for the lead.
        helper: Option<ClaudeHeldHelper>,
    },
    /// Answer it with no decision once its call is captured: an edit's file copied through
    /// [`keep_copy_then_answer`], a command's window opened through
    /// [`ClaudeCommandWindows::open_then_answer`].
    CaptureBeforeTool {
        /// The request's id.
        request_id: ClaudeInboundRequestId,
        /// The capture the call takes.
        capture: ClaudeToolCapture,
    },
    /// Answer it with no decision, then close the window of the command call `tool_use_id` as
    /// [`ClaudeCommandWindows::take_post_hook`] says: a post-tool hook on a command that runs
    /// with no wrapper.
    CaptureAfterTool {
        /// The request's id.
        request_id: ClaudeInboundRequestId,
        /// The call the hook ran after.
        tool_use_id: String,
        /// How the call ended.
        end: ClaudeCommandEnd,
    },
    /// Answer it once the shell call it carries is checked for background work, through
    /// [`answer_background_work_check`].
    CheckBackgroundWork {
        /// The request's id.
        request_id: ClaudeInboundRequestId,
        /// The shell call to check.
        call: ClaudeShellCall,
        /// The call's tool-use id, `None` where the hook names none.
        tool_use_id: Option<String>,
        /// The calling helper's id, `None` on the lead.
        agent_id: Option<String>,
    },
    /// Answer or hold it through [`route_helper_start`](helper_calls::route_helper_start), which
    /// checks the session's posture before the pause decides: a call of the helper tool, by the
    /// lead or a helper.
    CheckHelperStart {
        /// The request's id.
        request_id: ClaudeInboundRequestId,
        /// The calling helper's id, `None` on the lead.
        agent_id: Option<String>,
        /// What the call asked for, where it names an ask, a model or an effort its helper starts
        /// with.
        helper_call: Option<ClaudeHelperCall>,
    },
    /// Answer or hold it through [`route_message_target`](helper_calls::route_message_target),
    /// which checks the helper a message call aims at before the pause decides: a call of the
    /// message tool that names a recipient.
    CheckMessageTarget {
        /// The request's id.
        request_id: ClaudeInboundRequestId,
        /// The calling helper's id, `None` on the lead.
        agent_id: Option<String>,
        /// The recipient the call names.
        to: String,
    },
    /// Answer it through [`answer_peer_send`], which reads whether the recipient a message call
    /// names is another session: a message call that names a recipient, seen by the send hook.
    ///
    /// [`answer_peer_send`]: crate::hooks::peer_send::answer_peer_send
    CheckPeerSend {
        /// The request's id.
        request_id: ClaudeInboundRequestId,
        /// The recipient the call names.
        to: String,
    },
    /// Answer it with no decision once the helper call it names is forgotten: a failed call of the
    /// helper tool, which starts no helper.
    ForgetHelperCall {
        /// The request's id.
        request_id: ClaudeInboundRequestId,
        /// The failed call's id, `None` where the hook names none.
        call_id: Option<String>,
    },
    /// Answer it with no decision, then read the settings Claude Code dropped again: a settings
    /// file's change.
    ReadSettingsAgain {
        /// The request's id.
        request_id: ClaudeInboundRequestId,
    },
    /// Forget what the withdrawn request's helper call asked for, then hand the withdrawal on to
    /// the event side.
    Withdrawn {
        /// The withdrawn request's id.
        request_id: String,
    },
    /// Hand it on to the event side: every request the daemon's hooks do not answer.
    Forward(ClaudeInboundRequestEvent),
}

/// What a pre-tool hook's call takes before it is let run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeToolCapture {
    /// The copy of the file the call changes.
    Edit(ClaudeEdit),
    /// The window of the command the call runs with no wrapper, or the note of the shell call
    /// the wrapper runs.
    Command(ClaudeCommandTarget),
}

/// The helper whose call a pause holds, and whether this hold is the pause taking effect.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ClaudeHeldHelper {
    /// The helper's agent id.
    pub(crate) agent_id: String,
    /// Whether the helper's pause took effect with this hold.
    pub(crate) has_taken_effect: bool,
}

/// The members of a hook's input the daemon's hooks read.
#[derive(Deserialize)]
struct HookInput {
    #[serde(default, deserialize_with = "read_lenient")]
    agent_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    tool_name: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    tool_use_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    tool_input: Option<HookToolInput>,
    #[serde(default, deserialize_with = "read_lenient")]
    cwd: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    tool_response: Option<HookToolResponse>,
    #[serde(default, deserialize_with = "read_lenient")]
    error: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    effort: Option<HookEffort>,
}

// The effort a hook reports its calling agent working at in the current turn, after Claude Code
// fitted it to that agent's model.
#[derive(Deserialize)]
struct HookEffort {
    #[serde(default, deserialize_with = "read_lenient")]
    level: Option<String>,
}

// The members of a post-tool hook's tool response the daemon's hooks read: the background task a
// shell call left running, or a `Monitor` call's task.
#[derive(Deserialize)]
struct HookToolResponse {
    #[serde(
        default,
        rename = "backgroundTaskId",
        deserialize_with = "read_lenient"
    )]
    background_task_id: Option<String>,
    #[serde(default, rename = "taskId", deserialize_with = "read_lenient")]
    task_id: Option<String>,
}

// The members of a hooked tool call's input the daemon's hooks read: a shell call's, the recipient
// of a message call, the file a file-changing call names, and the type, prompt, model and effort a
// helper call asks for.
#[derive(Deserialize)]
struct HookToolInput {
    #[serde(default, deserialize_with = "read_lenient")]
    command: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    ws: Option<HookWebSocket>,
    #[serde(default, deserialize_with = "read_lenient")]
    run_in_background: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    to: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    file_path: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    notebook_path: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    subagent_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    prompt: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    model: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    effort: Option<String>,
}

// A Monitor WebSocket watch carries a URL in place of a shell command.
#[derive(Deserialize)]
struct HookWebSocket {
    #[serde(default, rename = "url", deserialize_with = "read_is_non_empty_text")]
    has_url: bool,
}

/// What the Bash or Monitor hook has to check before the tool can run.
#[derive(Debug)]
pub(crate) enum ClaudeShellCall {
    /// A command that may start a separate provider session.
    Command(String),
    /// A Monitor watch with no shell command.
    WebSocket,
    /// A hook with no usable tool name or input.
    Unreadable,
}

/// What a helper's `Agent` call asked for, read from its pre-tool hook: the ask it hands the
/// helper, and the model and effort it names, by its call id.
#[derive(Debug)]
pub(crate) struct ClaudeHelperCall {
    /// The call's id, which its helper's start names.
    pub(crate) call_id: String,
    /// The hook request that carried it, which a withdrawal names.
    pub(crate) request_id: String,
    /// The calling helper's agent id, `None` on the lead's call.
    pub(crate) caller_agent_id: Option<String>,
    /// The ask the call hands its helper, its `prompt`, whole.
    pub(crate) ask: Option<MessageContent>,
    /// The model the call names.
    pub(crate) model_id: Option<ProviderToken>,
    /// The effort the call names, in Claude Code's word.
    pub(crate) effort: Option<ProviderToken>,
}

/// The effort a helper's own pre-tool hook reports it working at: the level Claude Code runs it at,
/// which may differ from what its `Agent` call asked for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ClaudeHelperEffort {
    /// The helper's agent id.
    pub(crate) agent_id: String,
    /// The effort, in Claude Code's word; `None` where the hook reports none, as on a model that
    /// works at no effort level.
    pub(crate) effort: Option<ProviderToken>,
}

lenient_object!(
    HookInput,
    HookToolInput,
    HookToolResponse,
    HookEffort,
    HookWebSocket
);

/// Routes the session's requests and withdrawals, returning the effort a helper reports on a
/// pre-tool hook. A message target and the posture for a helper start are checked before a pause.
pub(crate) fn route_claude_request(
    event: ClaudeInboundRequestEvent,
    session_id: &SessionId,
    level: Option<PermissionLevel>,
    legs: Option<&crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs>,
    pauses: &mut ClaudeRunPauses,
    helper_steers: &mut ClaudeHelperSteers,
    caller: impl FnOnce(Option<&str>) -> (Option<RunId>, bool),
) -> (ClaudeRequestRoute, Option<ClaudeHelperEffort>) {
    let agent_tools = legs.and_then(ClaudeAgentTools::of);
    let request = match event {
        ClaudeInboundRequestEvent::Cancel { request_id } => {
            pauses.withdraw_callback(session_id, &request_id);
            let route = ClaudeRequestRoute::Withdrawn { request_id };
            return (route, None);
        }
        ClaudeInboundRequestEvent::Request(request) => request,
    };
    let ClaudeInboundRequestBody::HookCallback(callback) = &request.body else {
        let route = ClaudeRequestRoute::Forward(ClaudeInboundRequestEvent::Request(request));
        return (route, None);
    };
    let Some(hook) = callback.callback_id.as_deref().and_then(RegisteredHook::of) else {
        let route = ClaudeRequestRoute::Forward(ClaudeInboundRequestEvent::Request(request));
        return (route, None);
    };
    let input = (hook != RegisteredHook::ResupplyPlan)
        .then(|| read_hook_input(callback))
        .flatten();
    if matches!(hook, RegisteredHook::PauseBeforeTool)
        && let Some(tools) = agent_tools
        && !input
            .as_ref()
            .and_then(|input| input.tool_name.as_deref())
            .is_some_and(|name| tools.allows(name))
    {
        let route = ClaudeRequestRoute::Answer {
            request_id: request.request_id,
            answer: ClaudeHookAnswer::Deny {
                reason: "This tool is not in this agent's tool list.".to_owned(),
            },
        };
        return (route, None);
    }
    let agent_id = hook_agent_id(input.as_ref());
    let (executing_run_id, is_at_cap) = if matches!(hook, RegisteredHook::PauseBeforeTool) {
        caller(agent_id.as_deref())
    } else {
        (None, false)
    };
    if is_at_cap {
        return (
            ClaudeRequestRoute::Answer {
                request_id: request.request_id,
                answer: ClaudeHookAnswer::Deny {
                    reason: sidekicks_provider::port::run_host::TURN_CAP_REASON.to_owned(),
                },
            },
            None,
        );
    }
    let helper_effort = if matches!(hook, RegisteredHook::PauseBeforeTool) {
        read_helper_effort(input.as_ref(), agent_id.as_deref())
    } else {
        None
    };
    let is_helper_start = is_helper_tool_call(input.as_ref());
    let message_to = message_recipient(input.as_ref());
    let call_id = hooked_call_id(
        callback,
        input.as_ref().and_then(|i| i.tool_use_id.as_deref()),
    );
    let request_id = request.request_id.clone();
    let pass_off_level = |at: PermissionLevel, request| {
        if level == Some(at) {
            ClaudeRequestRoute::Forward(ClaudeInboundRequestEvent::Request(request))
        } else {
            ClaudeRequestRoute::Answer {
                request_id: request_id.clone(),
                answer: ClaudeHookAnswer::Pass,
            }
        }
    };
    let route = match hook {
        RegisteredHook::ResupplyPlan => ClaudePlanRequest::route(request.request_id, callback),
        // The check comes before the pause, since a paused helper's call is held and later
        // released straight from the pause store.
        RegisteredHook::PauseBeforeTool if is_helper_start => {
            ClaudeRequestRoute::CheckHelperStart {
                helper_call: read_helper_call(
                    call_id,
                    input.as_ref(),
                    &request.request_id.wire,
                    agent_id.as_deref(),
                ),
                request_id: request.request_id,
                agent_id,
            }
        }
        RegisteredHook::PauseBeforeTool => {
            // Checked before the pause for the same reason as a helper start.
            if let Some(to) = message_to {
                ClaudeRequestRoute::CheckMessageTarget {
                    request_id: request.request_id,
                    agent_id,
                    to,
                }
            } else {
                let capture = read_hooked_capture(
                    session_id,
                    call_id.as_deref(),
                    input.as_ref(),
                    agent_id.as_deref(),
                    legs,
                    executing_run_id,
                );
                route_before_tool(pauses, session_id, request.request_id, agent_id, capture)
            }
        }
        RegisteredHook::PauseAfterBatch => pause_route(
            pauses.answer_after_batch(session_id, agent_id.as_deref()),
            request.request_id,
            agent_id,
        ),
        RegisteredHook::BackgroundWork => ClaudeRequestRoute::CheckBackgroundWork {
            tool_use_id: call_id,
            call: read_shell_call(input),
            request_id: request.request_id,
            agent_id,
        },
        RegisteredHook::DeliveryAtPrompt | RegisteredHook::DeliveryAfterFailure => {
            if agent_id.is_none() && input.is_some() {
                ClaudeRequestRoute::DeliveryNotes {
                    request_id: request.request_id,
                    hook_event_name: if hook == RegisteredHook::DeliveryAtPrompt {
                        "UserPromptSubmit"
                    } else {
                        "PostToolUseFailure"
                    },
                }
            } else {
                ClaudeRequestRoute::Answer {
                    request_id: request.request_id,
                    answer: ClaudeHookAnswer::Pass,
                }
            }
        }
        RegisteredHook::HelperSteerAfterTool if agent_id.is_none() && input.is_some() => {
            ClaudeRequestRoute::DeliveryNotes {
                request_id: request.request_id,
                hook_event_name: "PostToolUse",
            }
        }
        RegisteredHook::HelperSteerAfterTool | RegisteredHook::HelperSteerAtStop => {
            let waiting = agent_id
                .as_deref()
                .filter(|agent| !pauses.is_helper_held(session_id, agent))
                .and_then(|agent| helper_steers.take(*session_id, agent))
                .and_then(|messages| Some((messages.words()?, messages)));
            let request_id = request.request_id;
            match waiting {
                Some((words, messages)) => ClaudeRequestRoute::HelperMessages {
                    request_id,
                    answer: if matches!(hook, RegisteredHook::HelperSteerAtStop) {
                        ClaudeHookAnswer::Block { reason: words }
                    } else {
                        ClaudeHookAnswer::AddContext {
                            hook_event_name: "PostToolUse",
                            context: words,
                        }
                    },
                    messages,
                },
                None => ClaudeRequestRoute::Answer {
                    request_id,
                    answer: ClaudeHookAnswer::Pass,
                },
            }
        }
        RegisteredHook::PeerSend => match message_to {
            Some(to) => ClaudeRequestRoute::CheckPeerSend {
                request_id: request.request_id,
                to,
            },
            None => ClaudeRequestRoute::Answer {
                request_id: request.request_id,
                answer: ClaudeHookAnswer::Pass,
            },
        },
        RegisteredHook::CaptureAfterTool => {
            let response = input
                .as_ref()
                .and_then(|input| input.tool_response.as_ref());
            let end = ClaudeCommandEnd::read_after_tool(
                response.and_then(|response| response.background_task_id.as_deref()),
                response.and_then(|response| response.task_id.as_deref()),
            );
            capture_after_tool_route(call_id, request.request_id, end)
        }
        RegisteredHook::CaptureAfterFailedTool => {
            let end = ClaudeCommandEnd::read_after_failed_tool(
                input.as_ref().and_then(|input| input.error.as_deref()),
            );
            capture_after_tool_route(call_id, request.request_id, end)
        }
        RegisteredHook::HelperCallFailed => ClaudeRequestRoute::ForgetHelperCall {
            call_id,
            request_id: request.request_id,
        },
        RegisteredHook::SettingsChanged => ClaudeRequestRoute::ReadSettingsAgain {
            request_id: request.request_id,
        },
        RegisteredHook::QuestionBridge => pass_off_level(PermissionLevel::Sandboxed, request),
        RegisteredHook::PermissionDenied => pass_off_level(PermissionLevel::Reviewed, request),
        RegisteredHook::ReadJobsAtStop | RegisteredHook::McpToolCheck => {
            ClaudeRequestRoute::Forward(ClaudeInboundRequestEvent::Request(request))
        }
    };
    (route, helper_effort)
}

fn read_shell_call(input: Option<HookInput>) -> ClaudeShellCall {
    let Some((name, tool)) = input.and_then(|input| input.tool_name.zip(input.tool_input)) else {
        return ClaudeShellCall::Unreadable;
    };
    match (name.as_str(), tool.command, tool.ws) {
        (tool, Some(command), None)
            if CLAUDE_BASH_TOOLS.contains(&tool) && !command.trim().is_empty() =>
        {
            ClaudeShellCall::Command(command)
        }
        (CLAUDE_MONITOR_TOOL_NAME, None, Some(ws)) if ws.has_url => ClaudeShellCall::WebSocket,
        _ => ClaudeShellCall::Unreadable,
    }
}

/// Denies commands that start a separate provider session outside the app's control, even at
/// levels that never ask. Claude Code controls the lifetime of ordinary shell commands.
pub(crate) async fn answer_background_work_check(
    shell_lines: &ShellLineReadingBound,
    background_work: &Arc<BackgroundWorkForms>,
    call: ClaudeShellCall,
) -> ClaudeHookAnswer {
    let command = match call {
        ClaudeShellCall::Command(command) => command,
        ClaudeShellCall::WebSocket => return ClaudeHookAnswer::Pass,
        ClaudeShellCall::Unreadable => {
            return ClaudeHookAnswer::Deny {
                reason: "Could not read the command to check it before running.".to_owned(),
            };
        }
    };
    let background_work = Arc::clone(background_work);
    let refusal = shell_lines
        .read(command.len(), move |reader| {
            let reading = reader.read(&command);
            refuse_shell_command(&background_work, &[], reader, &reading)
        })
        .await
        .expect("a shell-line read never panics, and a panic ends the daemon");
    refusal.map_or(ClaudeHookAnswer::Pass, |reason| ClaudeHookAnswer::Deny {
        reason: reason.to_owned(),
    })
}

// The pause's route for a pre-tool callback taking `capture`: the pause decides first, so a
// denied call takes none and a held one keeps it for its continue; a passed call is captured
// before its answer, and any other call is answered now.
fn route_before_tool(
    pauses: &mut ClaudeRunPauses,
    session_id: &SessionId,
    request_id: ClaudeInboundRequestId,
    agent_id: Option<String>,
    mut capture: Option<ClaudeToolCapture>,
) -> ClaudeRequestRoute {
    let answer =
        pauses.answer_before_tool(session_id, agent_id.as_deref(), &request_id, &mut capture);
    match (answer, capture) {
        (ClaudePauseAnswer::Answer(ClaudeHookAnswer::Pass), Some(capture)) => {
            ClaudeRequestRoute::CaptureBeforeTool {
                request_id,
                capture,
            }
        }
        (answer, _) => pause_route(answer, request_id, agent_id),
    }
}

// A command's post-tool route for the call `call_id`, ended as `end`; a callback naming no call
// passes now.
fn capture_after_tool_route(
    call_id: Option<String>,
    request_id: ClaudeInboundRequestId,
    end: ClaudeCommandEnd,
) -> ClaudeRequestRoute {
    match call_id {
        Some(tool_use_id) => ClaudeRequestRoute::CaptureAfterTool {
            request_id,
            tool_use_id,
            end,
        },
        None => ClaudeRequestRoute::Answer {
            request_id,
            answer: ClaudeHookAnswer::Pass,
        },
    }
}

/// Returns whether the answer reached Claude Code. An answer that cannot be written
/// leaves Claude Code waiting on it for good, so it is recorded as `ControlAnswerFailed` and the
/// process is stopped, for the restart path to bring the session back.
pub(crate) async fn answer_claude_request(
    channel: &dyn ClaudeProcessChannel,
    session_id: &SessionId,
    provider_account_id: &ProviderAccountId,
    request_id: ClaudeInboundRequestId,
    answer: &impl Serialize,
) -> bool {
    let answer = serde_json::value::to_raw_value(answer)
        .expect("an answer the daemon composes always serializes");
    let failure = match channel
        .answer_inbound_request(request_id.clone(), answer)
        .await
    {
        ClaudeWriteAttempt::Written => return !request_id.withdrawn.is_cancelled(),
        ClaudeWriteAttempt::Failed {
            delivery: ClaudeWriteDelivery::Unsent,
            ..
        } if request_id.withdrawn.is_cancelled() => return false,
        ClaudeWriteAttempt::Failed { cause, .. } => cause,
    };
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: Some(provider_account_id.clone()),
        kind: DriverDiagnosticKind::ControlAnswerFailed,
        raw_wire_type: None,
        disposition_reason: describe_error(&failure),
        details: serde_json::Map::from_iter([
            (
                "sessionId".to_owned(),
                serde_json::Value::from(session_id.to_string()),
            ),
            (
                "requestId".to_owned(),
                serde_json::Value::from(bound_diagnostic_token(&request_id.wire)),
            ),
        ]),
    });
    channel.terminate().await;
    false
}

/// Answers the callbacks a helper's continue `released`, in order: one carrying an edit once its
/// file's copy is kept through `edit_checkpoint`, one carrying a command once its window is open
/// through `command_windows` as a window of `process`, the rest with their own answers. An answer
/// that cannot be written stops the process, as [`answer_claude_request`] does.
pub(crate) async fn answer_released_callbacks(
    (edit_checkpoint, stream): (
        Option<&Arc<dyn EditCheckpoint>>,
        Option<Arc<ClaudeSessionStream>>,
    ),
    command_windows: &ClaudeCommandWindows,
    channel: &dyn ClaudeProcessChannel,
    session_id: &SessionId,
    process: ProviderProcessIdentity,
    provider_account_id: &ProviderAccountId,
    released: Vec<ClaudeReleasedCallback>,
) {
    for callback in released {
        if callback.request_id.withdrawn.is_cancelled() {
            continue;
        }
        match callback.capture {
            Some(ClaudeToolCapture::Command(target)) => {
                let opening = command_windows.begin_open(*session_id, process, target);
                command_windows
                    .open_then_answer(opening, channel, provider_account_id, callback.request_id)
                    .await;
            }
            Some(ClaudeToolCapture::Edit(edit)) => {
                keep_copy_then_answer(
                    edit_checkpoint,
                    channel,
                    provider_account_id,
                    callback.request_id,
                    edit.begin(stream.as_ref().map(|stream| &stream.file_tool_writes)),
                )
                .await;
            }
            None => {
                answer_claude_request(
                    channel,
                    session_id,
                    provider_account_id,
                    callback.request_id,
                    &callback.answer,
                )
                .await;
            }
        }
    }
}

// What the helper call `call_id` asks for: `None` where it names no call id, or names no ask and no
// model or effort the contract holds. A fork runs on its caller's model and effort, so only its
// ask is read.
fn read_helper_call(
    call_id: Option<String>,
    input: Option<&HookInput>,
    request_id: &str,
    caller_agent_id: Option<&str>,
) -> Option<ClaudeHelperCall> {
    let call_id = call_id?;
    let tool_input = input?.tool_input.as_ref()?;
    let ask = tool_input
        .prompt
        .clone()
        .and_then(|prompt| MessageContent::new(prompt).ok());
    let token = |text: &Option<String>| text.clone().and_then(|text| ProviderToken::new(text).ok());
    let (model_id, effort) =
        if tool_input.subagent_type.as_deref() == Some(CLAUDE_FORK_SUBAGENT_TYPE) {
            (None, None)
        } else {
            (token(&tool_input.model), token(&tool_input.effort))
        };
    if ask.is_none() && model_id.is_none() && effort.is_none() {
        return None;
    }
    Some(ClaudeHelperCall {
        call_id,
        request_id: request_id.to_owned(),
        caller_agent_id: caller_agent_id.map(str::to_owned),
        ask,
        model_id,
        effort,
    })
}

// The effort the helper `agent_id` reports in its own hook's input, the level Claude Code runs its
// turn at and never what a helper call it makes asks for, its absence read as no effort level;
// `None` on the lead's hook, which names no agent, and where the level is longer than the contract
// holds.
fn read_helper_effort(
    input: Option<&HookInput>,
    agent_id: Option<&str>,
) -> Option<ClaudeHelperEffort> {
    let agent_id = agent_id?;
    let effort = input
        .and_then(|input| input.effort.as_ref())
        .and_then(|effort| effort.level.clone())
        .map(ProviderToken::new)
        .transpose()
        .ok()?;
    Some(ClaudeHelperEffort {
        agent_id: agent_id.to_owned(),
        effort,
    })
}

// A pause's route: an answer now, or a hold, which names the helper it holds.
fn pause_route(
    answer: ClaudePauseAnswer,
    request_id: ClaudeInboundRequestId,
    agent_id: Option<String>,
) -> ClaudeRequestRoute {
    match answer {
        ClaudePauseAnswer::Answer(answer) => ClaudeRequestRoute::Answer { request_id, answer },
        ClaudePauseAnswer::Hold { has_taken_effect } => ClaudeRequestRoute::Held {
            helper: agent_id.map(|agent_id| ClaudeHeldHelper {
                agent_id,
                has_taken_effect,
            }),
        },
    }
}

// Preserve the original caller across any pause before the tool is allowed to run.
fn read_hooked_capture(
    session_id: &SessionId,
    tool_use_id: Option<&str>,
    input: Option<&HookInput>,
    agent_id: Option<&str>,
    legs: Option<&crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs>,
    executing_run_id: Option<RunId>,
) -> Option<ClaudeToolCapture> {
    let input = input?;
    let tool_input = input.tool_input.as_ref();
    if let Some(mut edit) = read_claude_edit(
        session_id,
        input.tool_name.as_deref()?,
        tool_input.and_then(|tool_input| tool_input.file_path.as_deref()),
        tool_input.and_then(|tool_input| tool_input.notebook_path.as_deref()),
        input.cwd.as_deref(),
        tool_use_id,
        legs.and_then(|legs| legs.guest.as_ref())
            .map(|guest| &guest.place),
    ) {
        if let (ClaudeEdit::Named(_, edit), Some(run)) = (&mut edit, executing_run_id) {
            edit.caller = EditCaller::Run(run);
        }
        return Some(ClaudeToolCapture::Edit(edit));
    }
    let wrapped = legs.is_some_and(|legs| legs.command_channel.is_some());
    let mut command = read_hooked_command(session_id, tool_use_id, input, agent_id, wrapped)?;
    command.executing_run_id = executing_run_id;
    Some(ClaudeToolCapture::Command(command))
}

fn read_hooked_command(
    session_id: &SessionId,
    tool_use_id: Option<&str>,
    input: &HookInput,
    agent_id: Option<&str>,
    wrapped: bool,
) -> Option<ClaudeCommandTarget> {
    let tool_name = input.tool_name.as_deref()?;
    let tool_input = input.tool_input.as_ref();
    read_claude_command_target(
        session_id,
        tool_name,
        tool_input.and_then(|tool_input| tool_input.command.as_deref()),
        tool_use_id,
        agent_id,
        tool_input.and_then(|tool_input| tool_input.run_in_background),
        wrapped,
    )
}

/// The hook's input, `None` where it carries none or none the hooks read.
fn read_hook_input(callback: &ClaudeHookCallback) -> Option<HookInput> {
    let input = callback.input.as_deref()?;
    serde_json::from_str::<LenientElement<HookInput>>(input.get())
        .ok()?
        .0
}

/// The calling helper's id, never empty; `None` on the lead.
fn hook_agent_id(input: Option<&HookInput>) -> Option<String> {
    input
        .and_then(|input| input.agent_id.clone())
        .filter(|id| !id.is_empty())
}

/// Whether the hooked call is one of the helper tool.
fn is_helper_tool_call(input: Option<&HookInput>) -> bool {
    input.and_then(|input| input.tool_name.as_deref()) == Some(CLAUDE_HELPER_TOOL_NAME)
}

/// The recipient a call of the message tool names, never empty; `None` for any other call.
fn message_recipient(input: Option<&HookInput>) -> Option<String> {
    input
        .filter(|input| input.tool_name.as_deref() == Some(CLAUDE_MESSAGE_TOOL_NAME))
        .and_then(|input| input.tool_input.as_ref()?.to.clone())
        .filter(|to| !to.is_empty())
}

/// The hooked call's id: the callback's, else its input's, never empty.
pub(crate) fn hooked_call_id(
    callback: &ClaudeHookCallback,
    input_id: Option<&str>,
) -> Option<String> {
    callback
        .tool_use_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .or(input_id)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests;
