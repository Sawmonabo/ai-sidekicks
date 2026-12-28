//! The one-turn process: a session's process brought up over a copy of its conversation that
//! Claude Code keeps no file of, sent one message, and read until its lead `result`. No one watches
//! it, so every tool ask is denied. Messages still respect the session's stops and pauses. Tool
//! servers answer as on the session's own process, and a stop ends it at once. A process given a
//! channel apart from the session's, a staged review's, makes each of its commands a row under its
//! run, any left open ending with the process.

use std::sync::Arc;

use serde_json::Value;
use sidekicks_contracts::event::declared_variants::ProviderBlock;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::question::QuestionClose;
use sidekicks_contracts::run::failure_cause::RunFailureCause;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::driver::contract::generation::PassAdmission;
use sidekicks_provider::mcp::elicitation_form::compose_elicitation_result;
use sidekicks_provider::outbound_text::OutboundText;
use sidekicks_provider::port::agent_hook::HookDispatch;
use sidekicks_provider::port::question::QuestionReply;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use tokio_util::sync::CancellationToken;

use crate::compaction::summary::read_compaction_summary;
use crate::delivery::commands::ClaudeCommandChannel;
use crate::delivery::messages::ClaudeMessageFrame;
use crate::delivery::requests::answers::compose_claude_ask_deny;
use crate::delivery::stream::read_frame_members;
use crate::delivery::streamed_blocks::{
    ClaudeFrameBlocks, ClaudeStreamedResponses, read_stream_event,
};
use crate::delivery::system::read_claude_refusal_without_fallback;
use crate::delivery::turn_end::{ClaudeTerminalReason, result_failure_detail, result_succeeded};
use crate::event_normalizer::{ClaudeWireFrameKind, is_claude_result_frame_kind};
use crate::hooks::callbacks::helper_calls::ClaudeMessageChecks;
use crate::hooks::callbacks::{
    CopyHelpers, answer_claude_request, answer_copy_hook, write_claude_answer,
};
use crate::hooks::command_capture::ClaudeCommandOwner;
use crate::hooks::pause::ClaudeHookAnswer;
use crate::session::controls::ClaudeStagedOpening;
use crate::session::errors::ClaudeSessionError;
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::process::{ClaudeCodeProcess, ClaudeProcessOutput, ClaudeStreamFrame};
use crate::session::tool_server_calls::{ClaudeToolServerCallContext, ClaudeToolServerCalls};
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::ClaudePermissionMode;
use crate::session::transport::declarations::{
    ClaudeInboundFrameObservation, ClaudeMessageUsageObservation, ClaudeModelCost,
};
use crate::session::transport::inbound::{
    ClaudeInboundAnswer, ClaudeInboundError, ClaudeInboundRequest, ClaudeInboundRequestBody,
    ClaudeInboundRequestEvent, raw_answer,
};
use crate::session::transport::user_message::{
    ClaudeContinueWrite, ClaudeWriteAttempt, ClaudeWriteDelivery, compose_claude_user_frame,
};
use crate::spawn::arguments::ClaudeConversationStart;
use crate::spawn::launch::bring_up::{
    ClaudeBringUpRequest, ClaudeRunVisibility, ClaudeSessionSpawn, bring_up_claude_process,
    compose_claude_session_start_permissions,
};
use crate::spawn::launch::control_only::{ClaudeShortProcessArrival, ForwardedArrivals};
use crate::spawn::launch::questions::{QuestionSource, run_question};
use crate::spawn::launch::{ClaudeLaunchError, ClaudeProcessLauncher};
use crate::spawn::settings::ClaudePreApprovals;

/// What a process no one watches answers a tool ask with: it has no one to ask.
const CLAUDE_UNWATCHED_ASK_DENIAL: &str = "No one is here to approve a tool on this turn.";

/// One unkept turn to run.
pub(crate) struct ClaudeOneTurnRequest<'a> {
    /// A queued staged review admits its first frame on this process.
    pub(crate) staged: Option<&'a ClaudeStagedOpening>,
    /// What the session's processes are spawned from.
    pub(crate) spawn: ClaudeSessionSpawn<'a>,
    /// The account the turn runs on.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The conversation copied; `None` starts from an empty one.
    pub(crate) resume_handle: Option<String>,
    /// The mode the turn runs in in place of its level's own; `None` keeps the level's.
    pub(crate) permission_mode: Option<ClaudePermissionMode>,
    /// What the turn may do unasked; with only deny rules, it loads none of the person's settings
    /// files.
    pub(crate) pre_approvals: ClaudePreApprovals<'a>,
    /// Whether the person sees the turn, which decides whether their hooks run in it.
    pub(crate) visibility: ClaudeRunVisibility,
    /// Isolated generation and fallback titles must still have the selected payer at send.
    pub(crate) admission: Option<PassAdmission>,
    /// Admission for a saved hook's isolated decision pass.
    pub(crate) hook: Option<HookDispatch>,
    /// The one message.
    pub(crate) text: OutboundText,
    /// Ends the turn and its process at once when canceled.
    pub(crate) stop: CancellationToken,
    /// The session's stops and pauses for messages from a copy.
    pub(crate) message_checks: Option<ClaudeMessageChecks>,
}

/// What the lead frames so far say about the turn's reply.
#[derive(Debug, Default)]
pub(super) struct OneTurnReading {
    // The responses the lead streamed and the block each last started.
    responses: ClaudeStreamedResponses,
    // The id of the last assistant message.
    provider_message_id: Option<String>,
    // The block of the last assistant message the reply is.
    provider_block: Option<ProviderBlock>,
    // The provider's own sign-in or allowance refusal when the turn ends in error.
    account_error: Option<RefusalCode>,
    // The last refusal.
    refusal: Option<RunFailureCause>,
    // The text of the last compaction summary.
    compaction_summary: Option<String>,
}

/// The reply of one unkept turn.
#[derive(Debug)]
pub(crate) struct ClaudeOneTurnReply {
    /// The `result` text, empty where it carries none.
    pub(crate) text: String,
    /// The lead's last assistant message, the one the `result` text repeats.
    pub(crate) provider_message_id: Option<String>,
    /// The block of that message the `result` text repeats.
    pub(crate) provider_block: Option<ProviderBlock>,
    /// The turn's last refusal, as Claude Code reads a turn.
    pub(crate) refusal: Option<RunFailureCause>,
    /// The text of the summary a compaction in the turn wrote, where one did.
    pub(crate) compaction_summary: Option<String>,
}

/// What one one-turn process spent: each message it streamed, its helpers' among them, at its last
/// reading in arrival order, and the per-model figures its lead `result` states.
#[derive(Debug, Default)]
pub(crate) struct ClaudeOneTurnSpend {
    /// The id the process's conversation was minted under.
    pub(crate) thread_id: String,
    /// Each message's usage.
    pub(crate) messages: Vec<ClaudeMessageUsageObservation>,
    /// The lead `result`'s spend per model; `None` where no result came or it stated none.
    pub(crate) model_costs: Option<Vec<ClaudeModelCost>>,
}

/// How one unkept turn ended: its reply or failure, and its process's spend, `None` where no
/// process came up.
#[derive(Debug)]
pub(crate) struct ClaudeOneTurnOutcome {
    /// The reply, or why there is none.
    pub(crate) reply: Result<ClaudeOneTurnReply, ClaudeLaunchError>,
    /// What the process spent, however the turn ended.
    pub(crate) spend: Option<ClaudeOneTurnSpend>,
}

/// Runs one unkept turn on `executable`: brings the process up, sends the message, and reads the
/// lead's assistant messages and refusals until its `result`, with every frame's spend up to the
/// turn's end. The process is closed as a session closes once the turn ends, or terminated at once
/// on a stop. The reply fails with `TurnStopped` on a stop, `TurnErrored` on an error `result` with
/// no refusal, `Unanswered` when the process exits first, `MessageUnwritten` when the message could
/// not be written, and as the bring-up does, with no spend.
pub(crate) async fn run_claude_one_turn(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    shell_lines: &ShellLineReadingBound,
    mut request: ClaudeOneTurnRequest<'_>,
) -> ClaudeOneTurnOutcome {
    if matches!(request.pre_approvals, ClaudePreApprovals::DenyRulesOnly(_)) {
        let legs = request.spawn.legs;
        request.spawn.path_rules = legs.path_rules();
        let permissions = match compose_claude_session_start_permissions(
            &request.spawn,
            request.pre_approvals,
            &[],
            None,
            None,
        ) {
            Ok(permissions) => permissions,
            Err(error) => {
                return ClaudeOneTurnOutcome {
                    reply: Err(error.into()),
                    spend: None,
                };
            }
        };
        return run_question(
            launcher,
            executable,
            QuestionSource::Session(legs),
            request.resume_handle,
            permissions,
            &request.text,
            &request.stop,
        )
        .await;
    }
    let legs = request.spawn.legs;
    let session_id = legs.session_id;
    let background_work = &legs.background_work;
    let servers = request.spawn.in_process_servers.cloned();
    let provider_account_id = request.provider_account_id;
    let command_channel = request.spawn.legs.command_channel.clone();
    let apart_run = command_channel
        .as_deref()
        .and_then(ClaudeCommandChannel::apart_run);
    let (listener, mut arrivals) = ForwardedArrivals::for_output(
        ClaudeProcessOutput::OrderedStream,
        request.staged.map(|opening| Arc::clone(&opening.commands)),
        request
            .staged
            .map(|opening| (Arc::clone(&opening.permission), provider_account_id.clone())),
    );
    let provider_session_id = mint_uuid_v7().to_string();
    let account = ClaudeProcessAccount::new(Some(provider_account_id.clone()));
    let brought_up = match bring_up_claude_process(
        launcher,
        executable,
        ClaudeBringUpRequest {
            has_hand_off_plan: false,
            confirm_model_for: None,
            spawn: request.spawn,
            provider_session_id: provider_session_id.clone(),
            account,
            conversation: ClaudeConversationStart::Unkept {
                resume_handle: request.resume_handle,
            },
            listener,
            turn_holds: None,
            permission_mode: request.permission_mode,
            messaging_socket: None,
            visibility: request.visibility,
        },
    )
    .await
    {
        Ok(brought_up) => brought_up,
        Err(error) => {
            // A process that never came up ended whatever task it had.
            if let Some(apart_run) = apart_run {
                apart_run.end();
            }
            return ClaudeOneTurnOutcome {
                reply: Err(error),
                spend: None,
            };
        }
    };
    let mut helpers = CopyHelpers::new(
        request.message_checks.as_ref(),
        brought_up
            .settings_readback
            .ultracode
            .as_ref()
            .is_some_and(|setting| setting.is_on),
    );
    let process = brought_up.process;
    if let Some(apart_run) = apart_run {
        apart_run.serve(Arc::clone(&process) as Arc<dyn ClaudeProcessChannel>);
    }
    let calls = ClaudeToolServerCalls::default();
    let mut spend = ClaudeOneTurnSpend {
        thread_id: provider_session_id,
        ..ClaudeOneTurnSpend::default()
    };
    let turn = async {
        let permission = match request.staged {
            Some(opening) => Some(
                opening
                    .admit(legs, &brought_up.initialize, &*process)
                    .await?,
            ),
            None => None,
        };
        if let Some(admission) = request.admission
            && !admission.admit().await
        {
            return Err(ClaudeLaunchError::TurnStopped);
        }
        send_turn(
            &process,
            &request.text,
            request.hook,
            &request.stop,
            request.staged.map(ClaudeStagedOpening::command_guard),
        )
        .await?;
        drop(permission);
        if let Some(opening) = request.staged {
            opening.written();
        }
        let mut reading = OneTurnReading::default();
        while let Some((arrival, _)) = arrivals.recv().await {
            match arrival {
                ClaudeShortProcessArrival::Frame(frame) => {
                    helpers.observe(&frame.observation);
                    spend.read_frame(&frame.observation);
                    // A helper's commands are rows under the run too.
                    if let Some(apart_run) = apart_run {
                        apart_run.read_frame(&frame.observation.frame_kind, &frame.text);
                    }
                    if let Some(reply) = reading.read(&frame) {
                        return reply;
                    }
                }
                ClaudeShortProcessArrival::Request(ClaudeInboundRequestEvent::Request(asked)) => {
                    if asked.request_id.withdrawn.is_cancelled() {
                        continue;
                    }
                    if let Some(answer) = answer_copy_hook(
                        &asked.body,
                        &session_id,
                        &mut helpers,
                        shell_lines,
                        background_work,
                        apart_run.map(|run| (&*run.windows, process.identity())),
                    )
                    .await
                    {
                        if !answer_claude_request(
                            &*process,
                            &session_id,
                            &provider_account_id,
                            asked.request_id,
                            &answer,
                        )
                        .await
                            && matches!(answer, ClaudeHookAnswer::Pass)
                        {
                            helpers.withdraw(&asked.body);
                        }
                        continue;
                    }
                    let context = ClaudeToolServerCallContext {
                        session_id,
                        provider_account_id: provider_account_id.clone(),
                        channel: Arc::clone(&process) as Arc<dyn ClaudeProcessChannel>,
                        servers: servers.clone(),
                        opening: None,
                    };
                    let refusal = apart_run.and_then(|run| {
                        let ClaudeInboundRequestBody::CanUseTool(ask) = &asked.body else {
                            return None;
                        };
                        run.windows.begin_refusal(
                            session_id,
                            process.identity(),
                            ask.tool_use_id.as_deref(),
                        )
                    });
                    if answer_unwatched(&calls, context, asked).await
                        && let Some(refusal) = refusal
                    {
                        refusal.written();
                    }
                }
                ClaudeShortProcessArrival::Request(ClaudeInboundRequestEvent::Cancel {
                    request_id,
                }) => {
                    calls.cancel(&request_id);
                }
                ClaudeShortProcessArrival::Overflow(error) => return Err(error),
                ClaudeShortProcessArrival::Exit => break,
            }
        }
        Err(ClaudeLaunchError::Unanswered {
            what: "the one-turn message".to_owned(),
        })
    };
    let reply = tokio::select! {
        reply = turn => reply,
        () = request.stop.cancelled() => Err(ClaudeLaunchError::TurnStopped),
    };
    calls.cancel_all();
    end_process(&process, request.stop.is_cancelled()).await;
    if let Some(apart_run) = apart_run {
        for closing in apart_run.windows.take_remaining(
            session_id,
            process.identity(),
            &ClaudeCommandOwner::Process,
        ) {
            apart_run.windows.close(closing);
        }
        apart_run.end();
    }
    ClaudeOneTurnOutcome {
        reply,
        spend: Some(spend),
    }
}

/// Routes a request on a process no one watches. Messages for an in-process tool server go to
/// that server and tool asks are denied. Returns whether an answer was written here.
pub(crate) async fn answer_unwatched(
    calls: &ClaudeToolServerCalls,
    context: ClaudeToolServerCallContext,
    asked: ClaudeInboundRequest,
) -> bool {
    if let ClaudeInboundRequestBody::McpMessage(message) = asked.body {
        calls.start(context, asked.request_id, message);
        return false;
    }
    let Some(answer) = compose_unwatched_answer(asked.body) else {
        return false;
    };
    write_claude_answer(
        &*context.channel,
        &context.session_id,
        &context.provider_account_id,
        asked.request_id,
        answer,
    )
    .await
    .is_ok()
}

/// A short command with no tool server answers its requests here. A withdrawn
/// request that took no bytes leaves the command free to read its next frame.
pub(crate) async fn answer_short_request(
    channel: &dyn ClaudeProcessChannel,
    asked: ClaudeInboundRequest,
) -> Result<(), ClaudeSessionError> {
    let Some(answer) = compose_unwatched_answer(asked.body) else {
        return Ok(());
    };
    let withdrawn = asked.request_id.withdrawn.clone();
    match channel
        .answer_inbound_request(asked.request_id, answer)
        .await
    {
        ClaudeWriteAttempt::Written => Ok(()),
        ClaudeWriteAttempt::Failed {
            delivery: ClaudeWriteDelivery::Unsent,
            ..
        } if withdrawn.is_cancelled() => Ok(()),
        ClaudeWriteAttempt::Failed { cause, .. } => Err(ClaudeSessionError::InputUnwritable(cause)),
    }
}

// Short processes declare no dialog kinds. A response to another client's dialog
// could settle it on that person's behalf.
fn compose_unwatched_answer(body: ClaudeInboundRequestBody) -> Option<ClaudeInboundAnswer> {
    Some(match body {
        ClaudeInboundRequestBody::CanUseTool(_) => Ok(raw_answer(&compose_claude_ask_deny(
            CLAUDE_UNWATCHED_ASK_DENIAL,
        ))),
        ClaudeInboundRequestBody::Elicitation(_) => Ok(raw_answer(&compose_elicitation_result(
            &Value::Null,
            &QuestionReply::Close(QuestionClose::Declined),
        ))),
        ClaudeInboundRequestBody::McpMessage(_) | ClaudeInboundRequestBody::HookCallback(_) => {
            Err(ClaudeInboundError::Unavailable)
        }
        ClaudeInboundRequestBody::RequestUserDialog(_) => return None,
        ClaudeInboundRequestBody::Rejected(error) => Err(error),
    })
}

impl ClaudeOneTurnSpend {
    /// Takes `observation`'s spend: its message's reading raises that message, a new one appended,
    /// and a lead `result`'s figures are taken.
    pub(crate) fn read_frame(&mut self, observation: &ClaudeInboundFrameObservation) {
        if let Some(message) = &observation.message_usage {
            match (self.messages.iter_mut()).find(|kept| kept.message_id == message.message_id) {
                Some(kept) => kept.raise(message),
                None => self.messages.push(message.clone()),
            }
        }
        if observation.subagent_id.is_none() && is_claude_result_frame_kind(&observation.frame_kind)
        {
            self.model_costs.clone_from(&observation.model_costs);
        }
    }
}

impl OneTurnReading {
    /// Ignore helper frames and finish only at the lead result, retaining provider refusals.
    pub(super) fn read(
        &mut self,
        frame: &ClaudeStreamFrame,
    ) -> Option<Result<ClaudeOneTurnReply, ClaudeLaunchError>> {
        if frame.observation.subagent_id.is_some() {
            return None;
        }
        if let Some(kind) = ClaudeWireFrameKind::read(&frame.observation.frame_kind)
            && kind.is_result()
        {
            return Some(read_reply(frame, &kind, std::mem::take(self)));
        }
        read_lead_frame(frame, self);
        None
    }
}

// What a lead frame says of the reply, as Claude Code reads a turn: an assistant message's id, its
// block and the refusal it ends on, a refusal no other model took, and another model taking the
// refused turn, which retracts the refusal. A streamed message's frame is the block the response
// last started; a whole message's is its last text block.
fn read_lead_frame(frame: &ClaudeStreamFrame, reading: &mut OneTurnReading) {
    let frame_kind = frame.observation.frame_kind.as_str();
    if frame_kind == "system/model_refusal_fallback" {
        reading.refusal = None;
        return;
    }
    match frame_kind {
        "user" => {
            if let Some(summary) = read_compaction_summary(&frame.text) {
                reading.compaction_summary = Some(summary);
            }
        }
        "stream_event" => {
            if let Some(event) = read_stream_event(&frame.text) {
                reading.responses.observe(&event);
            }
        }
        "rate_limit_event" => {
            if let Ok(value) = serde_json::from_str::<Value>(&frame.text)
                && value
                    .pointer("/rate_limit_info/status")
                    .and_then(Value::as_str)
                    == Some("rejected")
            {
                reading.account_error = Some(RefusalCode::ProviderAccountAllowanceExhausted);
            }
        }
        "assistant" => {
            let Ok(message) = serde_json::from_str::<ClaudeMessageFrame>(&frame.text) else {
                return;
            };
            if message.error() == Some(crate::delivery::stream::CLAUDE_LOGIN_REFUSAL) {
                reading.account_error = Some(RefusalCode::ProviderAccountNotAuthenticated);
            }
            if let Some(id) = message.provider_message_id() {
                reading.provider_message_id = Some(id.to_owned());
                reading.provider_block =
                    match reading.responses.take_frame(id, message.block_count()) {
                        ClaudeFrameBlocks::Started(started) => started.provider_block(),
                        ClaudeFrameBlocks::Unstarted { offset, attempt } => message
                            .last_text_index()
                            .and_then(|index| ProviderBlock::new(offset + index, attempt)),
                    };
            }
            if let Some(refusal) = message.refusal() {
                reading.refusal = Some(refusal);
            }
        }
        "system/model_refusal_no_fallback" => {
            if let Ok(Value::Object(members)) = serde_json::from_str::<Value>(&frame.text) {
                reading.refusal = read_claude_refusal_without_fallback(&members);
            }
        }
        _ => {}
    }
}

fn read_reply(
    frame: &ClaudeStreamFrame,
    kind: &ClaudeWireFrameKind,
    reading: OneTurnReading,
) -> Result<ClaudeOneTurnReply, ClaudeLaunchError> {
    let members = read_frame_members(&frame.text).unwrap_or_default();
    let reason = ClaudeTerminalReason::read(&members);
    let result = Value::Object(members);
    let is_error = !result_succeeded(&result, kind, reason);
    let text = if is_error {
        result_failure_detail(result.as_object(), kind)
            .map_or_default(|text| text.as_str().to_owned())
    } else if let Some(answer) = result
        .get("structured_output")
        .filter(|answer| !answer.is_null())
    {
        answer.to_string()
    } else {
        result
            .get("result")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    if is_error && reading.refusal.is_none() {
        return Err(ClaudeLaunchError::TurnErrored {
            text,
            account_error: reading.account_error,
        });
    }
    Ok(ClaudeOneTurnReply {
        text,
        provider_message_id: reading.provider_message_id,
        provider_block: reading.provider_block,
        refusal: reading.refusal,
        compaction_summary: reading.compaction_summary,
    })
}

/// Write one message unless already stopped. Propagate a failed write to its caller.
pub(super) async fn send_turn(
    process: &ClaudeCodeProcess,
    text: &OutboundText,
    hook: Option<HookDispatch>,
    stop: &CancellationToken,
    guard: Option<ClaudeContinueWrite>,
) -> Result<(), ClaudeLaunchError> {
    let mut frame = compose_claude_user_frame(text, mint_uuid_v7().to_string(), Vec::new());
    frame.continuation = guard;
    if stop.is_cancelled() {
        return Err(ClaudeLaunchError::TurnStopped);
    }
    if let ClaudeWriteAttempt::Failed { cause, .. } = process.send_user_frame(frame, hook).await {
        return Err(ClaudeLaunchError::MessageUnwritten(cause));
    }
    Ok(())
}

/// A stopped turn ends its process at once. A finished one closes it as any session closes.
pub(super) async fn end_process(process: &ClaudeCodeProcess, is_stopped: bool) {
    if is_stopped {
        process.terminate().await;
    } else {
        process.close().await;
    }
}
