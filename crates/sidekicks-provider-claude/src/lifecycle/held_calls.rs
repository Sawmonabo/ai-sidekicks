//! The held tool-server calls of a session whose process is gone or whose turns an undo cuts: the
//! surviving tasks a closing live process is told to stop, the calls of a session no process runs,
//! at its close or at the start after a restart or a Stop, settled by the driver from the session's
//! log and what Claude Code kept of its conversation, and the named calls of an undo's cut turns,
//! stopped on the live process and closed stopped. A person's close of a session no process runs,
//! and the start that finishes a close a restart cut short, first stops its surviving tasks in a
//! process resumed for that alone, which runs no turn.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::future::join_all;
use futures::stream::{FuturesUnordered, StreamExt};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::{HeldCallsSettle, SettleHeldToolCallsParams};
use sidekicks_provider::port::held_tool_calls::HeldToolCall;
use sidekicks_provider::port::tool_server_route::ToolServerConversation;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout, timeout_at};

use super::{ClaudeDriver, internal};
use crate::delivery::commands::ClaudeTaskFrame;
use crate::delivery::mcp_tasks::ClaudeCallEvidence;
use crate::delivery::mcp_tasks::restore::{
    ClaudeHeldCallSettle, ClaudeKeptCall, ClaudeKeptCalls, ClaudeKeptCallsSource,
};
use crate::delivery::stream::ClaudeDeliveryStream;
use crate::event_normalizer::ClaudeWireFrameKind;
use crate::session::conversation_home::read_claude_conversation_home;
use crate::session::naming::{compose_resting_legs, stored_claude_conversation};
use crate::session::process::ClaudeStreamFrame;
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::restart::ended_process::ClaudeEndedConversation;
use crate::session::tool_server_calls::{ClaudeToolServerCallContext, ClaudeToolServerCalls};
use crate::session::transport::channel::{ClaudeControlGuard, ClaudeProcessChannel};
use crate::session::transport::control::{ClaudeControlRequest, ClaudePermissionMode};
use crate::session::transport::inbound::ClaudeInboundRequestEvent;
use crate::spawn::arguments::ClaudeConversationStart;
use crate::spawn::launch::bring_up::{
    ClaudeBringUpRequest, ClaudeRunVisibility, ClaudeSessionSpawn, open_claude_tool_servers,
};
use crate::spawn::launch::control_only::{
    ClaudeShortProcessArrival, ClaudeShortProcessMessage, ForwardedArrivals,
};
use crate::spawn::launch::one_turn::answer_unwatched;
use crate::spawn::legs::{ClaudeCallbackToolRegistry, bind_claude_callback_tools};

/// How long a person's close, or an undo, waits for Claude Code to take its held tasks' stops; at
/// rest, from the moment the resumed process is up to the last answer.
pub(super) const HELD_TASK_STOP_BOUND: Duration = Duration::from_secs(2);

/// The held background tasks of an undo's cut turns whose stop Claude Code refused or did not
/// answer within the bound, so their calls stay open and the undo does not go on.
#[derive(Debug, thiserror::Error)]
#[error("Claude Code did not take the stop of background task {}", .task_ids.join(", "))]
struct HeldTasksNotStopped {
    task_ids: Vec<String>,
}

/// Sends Claude Code's `stop_task` for each of `task_ids` on `channel`, all at once, and waits for
/// their answers; the caller bounds the wait, and dropping it withdraws the stops still waiting. A
/// refused or failed stop is logged.
pub(super) async fn stop_held_tasks(
    channel: &dyn ClaudeProcessChannel,
    task_ids: Vec<(String, ClaudeControlGuard)>,
) {
    join_all(
        task_ids
            .into_iter()
            .map(|(task_id, guard)| stop_held_task(channel, task_id, guard)),
    )
    .await;
}

// Sends Claude Code's `stop_task` for `task_id` on `channel` and answers whether Claude Code took
// it; a refused or failed stop is logged.
async fn stop_held_task(
    channel: &dyn ClaudeProcessChannel,
    task_id: String,
    guard: ClaudeControlGuard,
) -> bool {
    let stop = ClaudeControlRequest::StopTask {
        task_id: task_id.clone(),
    };
    match channel
        .send_control_request_if(stop, Some(guard), None)
        .await
    {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(
                %task_id,
                error = &error as &(dyn Error + 'static),
                "Claude Code did not take the stop of a held background task"
            );
            false
        }
    }
}

impl ClaudeDriver {
    /// Settles the held calls of `params`' session: at the start after a restart or a Stop, from
    /// the conversation its stored leg names, as a person's close of a session at rest would, its
    /// surviving tasks stopped first, else as the restart or the Stop left them; for an undo, the
    /// calls it names, stopped on the live process. Fails as the conversation's composition fails,
    /// and an undo's as its live settle fails.
    pub(crate) async fn settle_held_tool_calls(
        &self,
        params: SettleHeldToolCallsParams,
    ) -> Result<(), DriverError> {
        let SettleHeldToolCallsParams {
            session_id,
            provider_account_id,
            conversation,
            runtime_metadata,
            settle,
        } = params;
        // An undo's calls end stopped whatever Claude Code kept, so no kept file is read for them.
        let (settle, stops_surviving_tasks) = match settle {
            HeldCallsSettle::Undo { calls } => {
                return self.settle_cut_held_calls(session_id, calls).await;
            }
            HeldCallsSettle::Closed => (ClaudeHeldCallSettle::SessionClose, true),
            HeldCallsSettle::Restarted => (ClaudeHeldCallSettle::Restart, false),
            HeldCallsSettle::Stopped => (ClaudeHeldCallSettle::Stop, false),
        };
        let conversation = stored_claude_conversation(
            &self.sources,
            session_id,
            provider_account_id,
            conversation,
            read_claude_conversation_home(&runtime_metadata)
                .map_err(internal)?
                .as_deref(),
        )
        .await?;
        self.settle_held_calls_at_rest(
            session_id,
            Some(conversation),
            settle,
            stops_surviving_tasks,
        )
        .await;
        Ok(())
    }

    // Ends each of `calls`, the open calls of the turns an undo cuts, stopped on `session_id`'s
    // live process: each is set apart on the session's stream, its task stopped through Claude
    // Code's `stop_task`, each stop held to the bound alone, and the close of each stop Claude Code
    // took, or of each task that ended meanwhile, sent, landed before this answers. Fails
    // `NoLiveSession` when no process of the session lives, and naming each task whose stop was
    // refused or not answered within the bound, whose call stays open and is held on the stream
    // again, so its task's own ending closes it.
    async fn settle_cut_held_calls(
        &self,
        session_id: SessionId,
        calls: Vec<HeldToolCall>,
    ) -> Result<(), DriverError> {
        let parts = self.parts()?;
        let live = parts.run_start.live_session(session_id)?;
        let stream = parts.establishment.streams.get(session_id);
        let (calls, mut refused) =
            ClaudeDeliveryStream::begin_cut_held_call_stops(stream.as_deref(), calls);
        let channel = &*live.channel;
        let stops = join_all(calls.iter().map(|call| {
            let stream = stream.as_ref();
            async move {
                let Some(stream) = stream else {
                    return false;
                };
                let task = call.task_id.as_str();
                let guard = stream.stop_guard(task, call.tool_call_id.as_str(), true);
                timeout(
                    HELD_TASK_STOP_BOUND,
                    stop_held_task(channel, task.to_owned(), guard),
                )
                .await
                .unwrap_or(false)
            }
        }))
        .await;
        let settled =
            ClaudeDeliveryStream::finish_cut_held_call_stops(stream.as_deref(), calls, &stops);
        parts
            .establishment
            .task_services
            .delivery
            .close_held_calls_directly(session_id, stream.as_deref(), settled.ends)
            .await;
        refused.extend(settled.not_stopped);
        if refused.is_empty() {
            Ok(())
        } else {
            Err(DriverError::Internal(Box::new(HeldTasksNotStopped {
                task_ids: refused,
            })))
        }
    }

    /// Settles `session_id`'s open held calls for `settle`, by what `conversation` keeps of them,
    /// else the conversation the session's stored leg names; nothing before the log's read is
    /// registered. Where `stops_surviving_tasks`, each call's task Claude Code's record says still
    /// runs is first stopped in a process resumed on the conversation, and what Claude Code keeps
    /// is read again once it closed. A failed read of the log, or a failed composition of the
    /// session pieces, is logged and settles nothing; a conversation that cannot be read is logged
    /// and read as nothing kept, and so are kept files that cannot be read at a close, while after
    /// a restart or a Stop they are logged and leave every call open for Claude Code's own restore
    /// at the next resume.
    pub(super) async fn settle_held_calls_at_rest(
        &self,
        session_id: SessionId,
        conversation: Option<ClaudeEndedConversation>,
        settle: ClaudeHeldCallSettle,
        stops_surviving_tasks: bool,
    ) {
        let Some(reads) = self.sources.ports.held_tool_calls.port() else {
            return;
        };
        let calls = match reads.read_held_tool_calls(session_id).await {
            Ok(calls) => calls,
            Err(error) => {
                tracing::warn!(
                    %session_id,
                    error = &*error as &(dyn Error + 'static),
                    "a resting Claude Code session's held calls could not be read from its log, so \
                     none is settled"
                );
                return;
            }
        };
        if calls.iter().all(|call| call.end_cause.is_some()) {
            return;
        }
        let conversation = match conversation {
            Some(conversation) => Some(conversation),
            None => self
                .stored_conversation(session_id)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(
                        %session_id,
                        error = &error as &(dyn Error + 'static),
                        "the conversation of a closed Claude Code session could not be read, so \
                         its held calls are settled as nothing kept"
                    );
                    None
                }),
        };
        let kept = match conversation {
            Some(conversation) => {
                match ClaudeKeptCallsSource::of_conversation(&conversation)
                    .read()
                    .await
                {
                    Ok(kept) if stops_surviving_tasks => {
                        self.stop_surviving_tasks_at_rest(session_id, &calls, &conversation, kept)
                            .await
                    }
                    Ok(kept) => kept,
                    Err(error) => match settle {
                        ClaudeHeldCallSettle::Restart | ClaudeHeldCallSettle::Stop => {
                            tracing::warn!(
                                %session_id,
                                error = &error as &(dyn Error + 'static),
                                "what Claude Code keeps of a session's background calls could \
                                 not be read after a restart or a Stop, so each call stays open \
                                 for the session's next resume"
                            );
                            return;
                        }
                        ClaudeHeldCallSettle::ProcessExit | ClaudeHeldCallSettle::SessionClose => {
                            tracing::warn!(
                                %session_id,
                                error = &error as &(dyn Error + 'static),
                                "what Claude Code keeps of a closed session's background calls \
                                 could not be read, so each call still open ends with the process"
                            );
                            ClaudeKeptCalls::default()
                        }
                    },
                }
            }
            None => ClaudeKeptCalls::default(),
        };
        // Composed only once a call is open: a close in a fresh daemon may hold calls before any
        // session call composed the pieces.
        let parts = match self.parts() {
            Ok(parts) => parts,
            Err(error) => {
                tracing::warn!(
                    %session_id,
                    error = &error as &(dyn Error + 'static),
                    "a resting Claude Code session's held calls could not be settled before the \
                     run engine is ready"
                );
                return;
            }
        };
        parts
            .establishment
            .task_services
            .delivery
            .settle_held_calls_at_rest(session_id, calls, &kept, settle)
            .await;
    }

    // Stops, in a process resumed on `conversation` that runs no turn, the task of each open call
    // in `calls` that `kept` reads as recorded, one outliving the session's last process, and
    // answers what Claude Code keeps once that process closed. It takes the process's bring-up,
    // then at most `HELD_TASK_STOP_BOUND` for the stops, then the close's own wait, up to the
    // request deadline, while the process's requests are still answered. Answers `kept` itself
    // when no task survives, and, each logged, when the session's stored leg is missing or cannot
    // be read, its legs cannot be composed, no callback-tool host is registered, its in-process
    // servers cannot be opened, the process cannot start, or the new read fails.
    async fn stop_surviving_tasks_at_rest(
        &self,
        session_id: SessionId,
        calls: &[HeldToolCall],
        conversation: &ClaudeEndedConversation,
        kept: ClaudeKeptCalls,
    ) -> ClaudeKeptCalls {
        let surviving: HashMap<&str, &str> = calls
            .iter()
            .filter(|call| {
                call.end_cause.is_none()
                    && kept.call(call.tool_call_id.as_str(), call.task_id.as_str())
                        == ClaudeKeptCall::Recorded
            })
            .map(|call| (call.task_id.as_str(), call.tool_call_id.as_str()))
            .collect();
        if surviving.is_empty() {
            return kept;
        }
        let leg = match self.read_session_leg(session_id).await {
            Ok(Some(leg)) => leg,
            Ok(None) => {
                tracing::warn!(
                    %session_id,
                    "a closed Claude Code session's surviving tasks have no stored leg to resume \
                     them on, so none of them is stopped"
                );
                return kept;
            }
            Err(error) => {
                tracing::warn!(
                    %session_id,
                    error = &error as &(dyn Error + 'static),
                    "a closed Claude Code session's stored leg could not be read, so none of its \
                     surviving tasks is stopped"
                );
                return kept;
            }
        };
        let spawn_config = leg.spawn_config;
        let account = spawn_config.provider_account_id;
        let composed = async {
            let home = read_claude_conversation_home(&leg.runtime_metadata).map_err(internal)?;
            compose_resting_legs(
                &self.sources,
                session_id,
                account.clone(),
                None,
                home.as_deref(),
                spawn_config.tool_servers,
                spawn_config.execution_posture,
            )
            .await
        }
        .await;
        let mut legs = match composed {
            Ok(legs) => legs,
            Err(error) => {
                tracing::warn!(
                    %session_id,
                    error = &error as &(dyn Error + 'static),
                    "the process that stops a closed Claude Code session's surviving tasks could \
                     not be composed, so none of them is stopped"
                );
                return kept;
            }
        };
        // Even a resume that only stops surviving tasks must honor the session's server switches.
        let switches = async {
            self.parts()?
                .restarts
                .open_relaunch_legs(session_id, leg.id, false)
                .await
        }
        .await;
        match switches {
            Ok(services) => legs.on_mcp_server_status = services.on_mcp_server_status,
            Err(error) => {
                tracing::warn!(
                    %session_id,
                    error = &error as &(dyn Error + 'static),
                    "the surviving tasks could not be resumed with the session's server switches"
                );
                return kept;
            }
        }
        // The process names the daemon's in-process servers, so a task on one of them is restored
        // and stopped; it offers no callback tool, and its binding refuses a stray call.
        let host = match self.sources.ports.callback_tool_host.require_port() {
            Ok(host) => host,
            Err(error) => {
                tracing::warn!(
                    %session_id,
                    error = &error as &(dyn Error + 'static),
                    "the process that stops a closed Claude Code session's surviving tasks has no \
                     callback-tool host, so none of them is stopped"
                );
                return kept;
            }
        };
        let in_process_tool_servers = self.sources.ports.in_process_tool_servers.port();
        let (legs, callback_tools) = bind_claude_callback_tools(
            legs,
            &ClaudeCallbackToolRegistry {
                host,
                is_in_process_route_registered: in_process_tool_servers.is_some(),
            },
            None,
        );
        let servers = match open_claude_tool_servers(
            in_process_tool_servers,
            &legs,
            ToolServerConversation::mint(),
            callback_tools.dispatcher(),
            None,
        ) {
            Ok(servers) => servers,
            Err(error) => {
                callback_tools.rollback();
                tracing::warn!(
                    %session_id,
                    error = &error as &(dyn Error + 'static),
                    "the in-process tool servers of the process that stops a closed Claude Code \
                     session's surviving tasks could not be opened, so none of them is stopped"
                );
                return kept;
            }
        };
        let (listener, mut arrivals) = ForwardedArrivals::open();
        let resume_handle = conversation.provider_session_id.clone();
        let started = self
            .starts
            .start_session(ClaudeBringUpRequest {
                has_hand_off_plan: false,
                confirm_model_for: None,
                spawn: ClaudeSessionSpawn {
                    legs: &legs,
                    session_rules: &[],
                    step_bound: None,
                    in_process_servers: servers.as_ref(),
                    path_rules: legs.path_rules(),
                    // A surviving task on one of the person's servers is restored only where the
                    // server is loaded.
                    config_sources: Some(self.sources.as_ref()),
                },
                provider_session_id: resume_handle.clone(),
                account: ClaudeProcessAccount::new(Some(account.clone())),
                conversation: ClaudeConversationStart::Resume {
                    resume_handle,
                    is_copy: false,
                },
                listener,
                turn_holds: None,
                messaging_socket: None,
                // No one watches it: none of the person's hooks run, and its model is offered no
                // tool, so no call runs and no allow rule decides anything. Its stops are control
                // requests.
                permission_mode: Some(ClaudePermissionMode::DontAsk),
                visibility: ClaudeRunVisibility::Hidden {
                    offers_tools: false,
                },
            })
            .await;
        let channel = match started {
            Ok(started) => started.channel,
            Err(error) => {
                callback_tools.rollback();
                tracing::warn!(
                    %session_id,
                    error = &error as &(dyn Error + 'static),
                    "the process that stops a closed Claude Code session's surviving tasks did not \
                     start, so none of them is stopped"
                );
                return kept;
            }
        };
        let tool_calls = ClaudeToolServerCalls::default();
        let context = ClaudeToolServerCallContext {
            session_id,
            provider_account_id: account,
            channel: Arc::clone(&channel),
            servers,
            opening: None,
        };
        let stops = stop_restored_tasks(&tool_calls, &context, &mut arrivals, surviving);
        if timeout_at(Instant::now() + HELD_TASK_STOP_BOUND, stops)
            .await
            .is_err()
        {
            tracing::warn!(
                %session_id,
                "Claude Code had not restored and stopped every surviving task of a closed session \
                 by the close's deadline, so the stops still waiting are withdrawn"
            );
        }
        tool_calls.cancel_all();
        close_answering(&tool_calls, &context, &mut arrivals).await;
        ClaudeKeptCallsSource::of_conversation(conversation)
            .read()
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(
                    %session_id,
                    error = &error as &(dyn Error + 'static),
                    "what Claude Code keeps of a closed session's background calls could not be \
                     read again after their stops, so they settle as read before"
                );
                kept
            })
    }
}

// Sends `stop_task` on `context`'s process for each waiting call once Claude Code names it
// restored, by its `task_started` or a background list, answering what the process asks meanwhile
// as a process no one watches does, its in-process tool-server calls held in `tool_calls`. Ends
// once every task's stop is answered, or the process exits.
async fn stop_restored_tasks(
    tool_calls: &ClaudeToolServerCalls,
    context: &ClaudeToolServerCallContext,
    arrivals: &mut mpsc::Receiver<ClaudeShortProcessMessage>,
    waiting: HashMap<&str, &str>,
) {
    let mut candidates: HashMap<_, _> = waiting
        .into_iter()
        .map(|(id, tool)| {
            (
                id,
                RestoringCall {
                    tool,
                    evidence: ClaudeCallEvidence::default(),
                    current: Arc::new(AtomicBool::new(false)),
                    queued: false,
                },
            )
        })
        .collect();
    let mut stops = FuturesUnordered::new();
    while !stops.is_empty()
        || candidates
            .values()
            .any(|call| !call.queued && (call.evidence.matches() || !arrivals.is_empty()))
    {
        tokio::select! {
            // Claude can queue a list followed by a more specific start. Read all
            // available evidence before polling any stop, without waiting for a start.
            biased;
            arrival = arrivals.recv() => match arrival.map(|(arrival, _)| arrival) {
                Some(ClaudeShortProcessArrival::Frame(frame)) => {
                    let restored = take_restored_tasks(&frame, &mut candidates);
                    if !restored.is_empty() {
                        stops.push(stop_held_tasks(&*context.channel, restored));
                    }
                }
                Some(ClaudeShortProcessArrival::Request(event)) => {
                    answer_request_event(tool_calls, context, event).await;
                }
                Some(ClaudeShortProcessArrival::Overflow(_) | ClaudeShortProcessArrival::Exit)
                | None => return,
            },
            Some(()) = stops.next(), if !stops.is_empty() => {}
        }
    }
}

// Closes `context`'s process, answering what it asks meanwhile as `stop_restored_tasks` does, so
// a turn Claude Code starts on its tasks' notifications ends rather than holding the close.
async fn close_answering(
    tool_calls: &ClaudeToolServerCalls,
    context: &ClaudeToolServerCallContext,
    arrivals: &mut mpsc::Receiver<ClaudeShortProcessMessage>,
) {
    let mut closing = std::pin::pin!(context.channel.close());
    loop {
        tokio::select! {
            () = &mut closing => return,
            arrival = arrivals.recv() => match arrival.map(|(arrival, _)| arrival) {
                Some(ClaudeShortProcessArrival::Request(event)) => {
                    answer_request_event(tool_calls, context, event).await;
                }
                Some(ClaudeShortProcessArrival::Frame(_)) => {}
                Some(ClaudeShortProcessArrival::Overflow(_) | ClaudeShortProcessArrival::Exit)
                | None => {
                    closing.await;
                    return;
                }
            },
        }
    }
}

// Answers a request the process asks as a process no one watches does, its in-process tool-server
// calls held in `tool_calls`, or withdraws the call a cancel names.
async fn answer_request_event(
    tool_calls: &ClaudeToolServerCalls,
    context: &ClaudeToolServerCallContext,
    event: ClaudeInboundRequestEvent,
) {
    match event {
        ClaudeInboundRequestEvent::Request(asked) => {
            answer_unwatched(tool_calls, context.clone(), asked).await;
        }
        ClaudeInboundRequestEvent::Cancel { request_id } => {
            tool_calls.cancel(&request_id);
        }
    }
}

struct RestoringCall<'a> {
    tool: &'a str,
    evidence: ClaudeCallEvidence,
    current: Arc<AtomicBool>,
    queued: bool,
}

impl RestoringCall<'_> {
    // One stop per task. An already queued stop still checks the latest frame at the pipe.
    fn observe(&mut self, run: Option<&str>, agrees: bool, named: bool, restored: bool) {
        let accepted = self.evidence.observe(run, agrees, named);
        if !self.evidence.matches() {
            self.current.store(false, Ordering::Release);
        } else if accepted && restored {
            self.current.store(true, Ordering::Release);
        }
    }
}

fn take_restored_tasks(
    frame: &ClaudeStreamFrame,
    candidates: &mut HashMap<&str, RestoringCall<'_>>,
) -> Vec<(String, ClaudeControlGuard)> {
    let Some(task) = ClaudeTaskFrame::read(&frame.text) else {
        return Vec::new();
    };
    match ClaudeWireFrameKind::read(&frame.observation.frame_kind) {
        Some(ClaudeWireFrameKind::SystemBackgroundTasksChanged) => {
            for (id, entry) in task.listed_entries() {
                if let Some(call) = candidates.get_mut(id) {
                    call.observe(
                        entry.run_id(),
                        entry.matches_mcp_call(call.tool),
                        entry.names_call(),
                        true,
                    );
                }
            }
            if let Some(ids) = task.listed_task_ids() {
                let listed: HashSet<_> = ids.collect();
                candidates.retain(|id, call| {
                    if !listed.contains(*id) && call.queued {
                        call.current.store(false, Ordering::Release);
                        return false;
                    }
                    true
                });
            }
        }
        Some(
            kind @ (ClaudeWireFrameKind::SystemTaskStarted
            | ClaudeWireFrameKind::SystemTaskProgress
            | ClaudeWireFrameKind::SystemTaskUpdated
            | ClaudeWireFrameKind::SystemTaskNotification),
        ) => {
            if let Some(id) = task.task_id()
                && let Some(call) = candidates.get_mut(id)
            {
                let terminal = kind == ClaudeWireFrameKind::SystemTaskNotification;
                call.observe(
                    task.run_id(),
                    !terminal && task.matches_mcp_call(call.tool),
                    task.tool_use_id().is_some(),
                    kind == ClaudeWireFrameKind::SystemTaskStarted,
                );
            }
        }
        _ => return Vec::new(),
    }
    let mut restored = Vec::new();
    for (id, call) in candidates {
        if !call.queued && call.current.load(Ordering::Acquire) {
            let current = Arc::clone(&call.current);
            let guard: ClaudeControlGuard = Arc::new(move || current.load(Ordering::Acquire));
            restored.push(((*id).to_owned(), guard));
            call.queued = true;
        }
    }
    restored
}
