//! What one live process's task does with each arrival, in order: a frame of a process the slot
//! still binds opens a turn Claude Code started by itself, feeds the goal, helper and stream
//! readings, and leaves the running model and the cut of a turn too long for the window behind it,
//! which hands that turn's run its failure once answered; a turn end settles
//! the turn; a request goes through the daemon's hooks or on to the requests, an edit's copy or a
//! command's window and its answer spawned off the task, a command's window closed off it at its
//! post-tool hook, and a shell call the background-work hook denies left with no note or window;
//! the exit forgets everything the process held. A resumed process's lead frames wait until one
//! names the session it runs: one naming another conversation, or none named in time, fails the
//! run holding the turn and stops the process, and nothing of it is taken. What no closer reached
//! is closed at its caller's end: the lead's foreground commands at its turn's end, a helper's at
//! the helper's end, and every command of the process, background ones too, at the process's end.

use std::error::Error;
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use futures::future::BoxFuture;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::account::registry::ProviderAccountRegistry;
use sidekicks_provider::background_work::BackgroundWorkForms;
use sidekicks_provider::driver::delivery_dispatch::dispatch_delivery;
use sidekicks_provider::port::agent_tree_lookup::AgentTreeLookup;
use sidekicks_provider::port::edit_checkpoint::EditCheckpoint;
use sidekicks_provider::port::session_directory_lookup::SessionDirectoryLookup;
use sidekicks_provider::pricing::receiver::bearers::TelemetryHolderId;
use sidekicks_provider::process_registry::ProviderProcessRegistry;
use sidekicks_provider::run::delivery::{DeliveryBinding, InboundDelivery, RunMarker};
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport};
use sidekicks_provider::thread_frame_router::SubagentLifecycleEventType;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_std::scheduler::Scheduler;
use tokio::time::Instant;

use self::conversation_hold::{ClaudeConversationHold, ClaudeHeldArrival};
use super::{
    ClaudeOwnDelivery, ClaudeRoutedFrame, ClaudeSessionArrival, ClaudeSessionArrivalHandler,
};
use crate::compaction::bound::reapply_claude_compaction_bound;
use crate::delivery::claude_delivery_origin;
use crate::delivery::dialogs::ClaudeProviderDialogs;
use crate::delivery::requests::{ClaudeInboundRequests, ClaudeRequestSession};
use crate::delivery::reviewer::ClaudeReviewerCapture;
use crate::delivery::stream::daemon_ends::ClaudeStreamDialogPorts;
use crate::delivery::stream::{ClaudeDeliveryStream, ClaudeSessionStream, ClaudeSessionStreams};
use crate::goals::ClaudeGoalCommands;
use crate::goals::endings::ClaudeGoalEndings;
use crate::hooks::callbacks::helper_calls::{
    route_helper_start, route_helper_wake, route_message_target,
};
use crate::hooks::callbacks::{
    ClaudeHelperEffort, ClaudeRequestRoute, ClaudeToolCapture, answer_background_work_check,
    answer_claude_request, route_claude_request,
};
use crate::hooks::command_capture::{ClaudeCommandOwner, ClaudeCommandWindows};
use crate::hooks::edit_checkpoint::keep_copy_then_answer;
use crate::hooks::helper_limit::{ClaudeCountedProcess, ClaudeHelperLimit, answer_admitted_starts};
use crate::hooks::helper_steers::ClaudeHelperSteers;
use crate::hooks::hold_renewal::arm_hold_renewal;
use crate::hooks::pause::{ClaudeHookAnswer, ClaudeRunPauses};
use crate::hooks::peer_send::{ClaudePeerSendCheck, answer_peer_send};
use crate::inbox::listener::ClaudeSessionInboxes;
use crate::intervention::ClaudeInterventions;
use crate::live_sessions::read_claude_registry_folders;
use crate::run::controls::claude_dialog_session;
use crate::run::prompts::ClaudeSentPrompts;
use crate::run::rewind::ClaudeConversationCuts;
use crate::run::self_started_turns::ClaudeSelfStartedTurns;
use crate::run::settlement::ClaudeTurnSettlement;
use crate::session::added_folders::ClaudeAddedFolderReports;
use crate::session::context_reading::ClaudeContextReadings;
use crate::session::controls::ClaudeSessionControls;
use crate::session::establishment::figures::ClaudeHeldFigures;
use crate::session::idle_sleep::ClaudeIdleSleep;
use crate::session::ignored_settings::ClaudeIgnoredSettings;
use crate::session::inspector_reads::ClaudeInspectorReads;
use crate::session::process::ClaudeProcessEnd;
use crate::session::restart::ClaudeSessionRestarts;
use crate::session::restart::ended_process::claude_process_exit_of;
use crate::session::state::LiveClaudeSession;
use crate::session::tool_server_calls::ClaudeToolServerCalls;
use crate::session::transport::inbound::ClaudeInboundRequestEvent;
use crate::telemetry::ClaudeExports;

mod conversation_hold;

/// What every session's task shares.
pub(crate) struct ClaudeSessionTaskServices {
    /// The stream that turns frames into the run engine's deliveries.
    pub(crate) delivery: Arc<ClaudeDeliveryStream>,
    /// Each live session's stream.
    pub(crate) streams: Arc<ClaudeSessionStreams>,
    /// The requests Claude Code holds runs on.
    pub(crate) requests: Arc<ClaudeInboundRequests>,
    /// The choices Claude Code holds a run on.
    pub(crate) dialogs: Arc<ClaudeProviderDialogs<ClaudeStreamDialogPorts>>,
    /// The reviewer's blocks.
    pub(crate) reviewer: Arc<ClaudeReviewerCapture>,
    /// The messages written and not yet reported taken.
    pub(crate) prompts: Arc<Mutex<ClaudeSentPrompts>>,
    /// Every session's pauses.
    pub(crate) pauses: Arc<Mutex<ClaudeRunPauses>>,
    /// Every session's helper limit.
    pub(crate) helpers: Arc<Mutex<ClaudeHelperLimit>>,
    /// The words waiting for each running helper.
    pub(crate) helper_steers: Arc<Mutex<ClaudeHelperSteers>>,
    /// The interventions, which hold the steers a `Send now` keeps back.
    pub(crate) interventions: Arc<ClaudeInterventions>,
    /// The goal commands waiting on each session.
    pub(crate) goals: Arc<ClaudeGoalCommands>,
    /// Each session's goal as its endings leave it.
    pub(crate) goal_endings: Arc<ClaudeGoalEndings>,
    /// The runs of turns Claude Code starts by itself, and the session's slots and routes.
    pub(crate) self_started: ClaudeSelfStartedTurns,
    /// Each turn's settlement.
    pub(crate) settlement: ClaudeTurnSettlement,
    /// The cut of a turn too long to fit, which ends that turn's run once answered.
    pub(crate) cuts: Arc<ClaudeConversationCuts>,
    /// The bound on reading shell lines, which the background-work hook reads through.
    pub(crate) shell_lines: Arc<ShellLineReadingBound>,
    /// The program's scheduler, which renews a held helper's call before Claude Code's bound.
    pub(crate) scheduler: Arc<Scheduler>,
    /// Every provider's background work, which the background-work hook refuses.
    pub(crate) background_work: Arc<BackgroundWorkForms>,
    /// The session's agent tree, once registered, which the message-target check reads a
    /// helper's stored stop from, the helper-wake check whether it has ended and the send hook
    /// whether a recipient is a helper.
    pub(crate) agent_tree_lookup: Arc<PortRegistration<Arc<dyn AgentTreeLookup>>>,
    /// The daemon's session directory, once registered, which the send hook looks another session
    /// up in.
    pub(crate) session_directory_lookup: Arc<PortRegistration<Arc<dyn SessionDirectoryLookup>>>,
    /// The provider accounts, whose homes hold the live-session registries the send hook reads.
    pub(crate) provider_account_registry: Arc<PortRegistration<Arc<ProviderAccountRegistry>>>,
    /// The figures held for the installed build, which a model move reads the new reserve from.
    pub(crate) figures: Arc<ClaudeHeldFigures>,
    /// The environment the daemon started with, which names the person's own config folder.
    pub(crate) base_environment: Arc<[(String, String)]>,
    /// The copy kept before each edit a passed pre-tool hook lets run, once registered.
    pub(crate) edit_checkpoint: Arc<PortRegistration<Arc<dyn EditCheckpoint>>>,
    /// The windows of the commands that run with no wrapper, opened at their pre-tool hooks and
    /// closed at their post-tool hooks, with the notes of the shell calls the wrapper runs.
    pub(crate) command_windows: Arc<ClaudeCommandWindows>,
    /// Which process runs each session, each removed at its exit.
    pub(crate) processes: Arc<ProviderProcessRegistry>,
    /// The restarts of a process that ended on its own, and the build moves a turn held back.
    pub(crate) restarts: Arc<ClaudeSessionRestarts>,
    /// The session controls, which follow the lead's command lists and reviews.
    pub(crate) controls: Arc<ClaudeSessionControls>,
    /// The wake-ups and jobs each session keeps, read off its frames.
    pub(crate) idle_sleep: Arc<ClaudeIdleSleep>,
    /// Each session's inbox, bound once its first process is up.
    pub(crate) inboxes: Arc<ClaudeSessionInboxes>,
    /// Each session's context reads, asked after the frames that call for one.
    pub(crate) context_readings: Arc<ClaudeContextReadings>,
    /// Each live process's settings readings, read again after a settings file's change.
    pub(crate) ignored_settings: Arc<ClaudeIgnoredSettings>,
    /// Where each reading of the folders the person's own settings add is written on the record.
    pub(crate) added_folder_reports: Arc<ClaudeAddedFolderReports>,
    /// Each session process's export, which its streamed usage and lead `result`s feed and its
    /// end decides.
    pub(crate) exports: Arc<ClaudeExports>,
    /// What each session's processes showed the inspector, which keeps each `system/init`'s
    /// memory stores.
    pub(crate) inspector_reads: Arc<ClaudeInspectorReads>,
}

/// One live process's task: its session, its stream and its in-process tool-server calls.
pub(crate) struct ClaudeSessionTask {
    services: Arc<ClaudeSessionTaskServices>,
    live: Arc<LiveClaudeSession>,
    stream: Arc<ClaudeSessionStream>,
    tool_server_calls: ClaudeToolServerCalls,
    // The turn-ending `result` the stream set aside, whose settlement, the next `Terminal`
    // arrival, does not run.
    is_settlement_withheld: bool,
    // What a resumed process sent before naming the session it runs.
    hold: ClaudeConversationHold,
}

impl ClaudeSessionTask {
    /// The task of `live`'s process, whose frames `stream` reads.
    pub(crate) fn new(
        services: Arc<ClaudeSessionTaskServices>,
        live: Arc<LiveClaudeSession>,
        stream: Arc<ClaudeSessionStream>,
    ) -> Self {
        Self {
            services,
            live,
            stream,
            tool_server_calls: ClaudeToolServerCalls::default(),
            is_settlement_withheld: false,
            hold: ClaudeConversationHold::default(),
        }
    }

    // The holder the process's telemetry token was minted for, its spawn sequence.
    fn export_holder(&self) -> TelemetryHolderId {
        TelemetryHolderId::new(self.live.process_identity.spawn_sequence)
    }

    fn level(&self) -> Option<PermissionLevel> {
        lock(&self.live.settings)
            .execution_posture
            .as_ref()
            .map(ExecutionPosture::permission_level)
    }

    // Whether the session's slot still binds this process's channel and the process runs the
    // conversation it was resumed on: a process the slot no longer binds was retired by a close or
    // a rewind, and one running another conversation is being closed; neither acts on anything of
    // the session.
    fn is_bound(&self) -> bool {
        !self.stream.is_answering_other_conversation()
            && self
                .services
                .self_started
                .start
                .slots
                .binds_channel(self.live.session_id, &self.live.channel)
    }

    async fn take_routed_frame(&mut self, routed: ClaudeRoutedFrame) {
        // Held until the `Terminal` the reader queued behind the frame.
        if self.take_frame(routed).await {
            self.is_settlement_withheld = true;
        }
    }

    async fn take_turn_end(&mut self) {
        if self.is_settlement_withheld {
            self.is_settlement_withheld = false;
            return;
        }
        // A turn's end on a process the slot no longer binds settles nothing of the session.
        if !self.is_bound() {
            return;
        }
        self.stream.forget_lead_helper_calls();
        // Read at every turn's end, so no other turn's reading reaches a compaction.
        let compaction_end = self.stream.take_compaction_turn_end();
        if compaction_end.is_some() {
            let routes = &self.services.self_started.start.routes;
            routes.note_turn_freed(self.live.session_id);
        }
        let settlement = &self.services.settlement;
        settlement.settle_turn(&self.live, compaction_end).await;
        self.services
            .restarts
            .start_moves_waiting_for_turn(&self.live);
    }

    // A run's end the daemon settled or a cut's answer delivered, or one a withdrawn steer left,
    // may let its hold go with no turn's settlement after it, which a move parked waits for; a
    // process the slot no longer binds still answers a dispatch's caller, but starts no move and
    // sends no cut.
    async fn take_delivery(&self, delivery: ClaudeOwnDelivery) {
        let can_release_hold = matches!(
            delivery,
            ClaudeOwnDelivery::DaemonEnd { .. }
                | ClaudeOwnDelivery::CarriedRelease { .. }
                | ClaudeOwnDelivery::TooLongEnd { .. }
        );
        let too_long_run = self
            .services
            .delivery
            .take_own_delivery(&self.stream, delivery, self.is_bound())
            .await;
        if let Some(run_id) = too_long_run {
            self.services
                .cuts
                .hand_back_too_long_turn(Arc::clone(&self.live), run_id);
        }
        if can_release_hold && self.is_bound() {
            self.services
                .restarts
                .start_moves_waiting_for_turn(&self.live);
        }
    }

    // Takes one frame, answering whether it was a turn-ending `result` the stream set aside.
    async fn take_frame(&self, routed: ClaudeRoutedFrame) -> bool {
        let services = &self.services;
        let live = &self.live;
        let session_id = live.session_id;
        if !self.is_bound() {
            return false;
        }
        let observation = &routed.frame.observation;
        let is_turn_ending = routed.is_turn_ending;
        let (frame_kind, text) = (observation.frame_kind.as_str(), routed.frame.text.as_str());
        services
            .idle_sleep
            .observe_frame(session_id, frame_kind, text);
        if observation.subagent_id.is_none() {
            let is_run_held_at_read = routed.turn_at_read.lead.is_some();
            services
                .self_started
                .open_for_frame(live, &self.stream, frame_kind, text, is_run_held_at_read)
                .await;
            services
                .goals
                .observe_lead_frame(session_id, frame_kind, text);
            services
                .controls
                .observe_lead_frame(session_id, frame_kind, text)
                .await;
            if let Some(handshake) = &observation.handshake {
                if let Some(servers) = &handshake.mcp_servers {
                    live.report_mcp_servers(servers, frame_kind);
                }
                services
                    .inspector_reads
                    .keep_memory_stores(session_id, handshake.memory_stores.clone());
            }
        }
        // A helper's end, or a counted call answered with no helper started, frees the starts the
        // helper limit held behind it, on this process or a copy of the session.
        let admitted = lock(&services.helpers).observe_lifecycle(
            &session_id,
            ClaudeCountedProcess::Session,
            &routed.routed.helper_lifecycle,
            &observation.answered_call_ids,
        );
        for emission in &routed.routed.helper_lifecycle {
            if emission.event_type == SubagentLifecycleEventType::Completed {
                let helper = ClaudeCommandOwner::Helper(emission.subagent_id.clone());
                self.close_remaining_commands(&helper);
            }
        }
        answer_admitted_starts(&session_id, admitted).await;
        let lead_costs = (observation.subagent_id.is_none())
            .then(|| observation.model_costs.clone())
            .flatten();
        let holder = self.export_holder();
        for reading in &routed.routed.metered {
            services.exports.streamed(holder, &reading.delta);
        }
        let lead = routed.turn_at_read.lead.clone();
        let is_reviewed = self.level() == Some(PermissionLevel::Reviewed);
        let after = services
            .delivery
            .take_frame(&self.stream, routed, is_reviewed)
            .await;
        // A command's hold let go with no turn of its own lets a move parked for the turn go; any
        // other frame may end the last background work a relaunch owed from launch waits on.
        if after.is_command_hold_released {
            services.restarts.start_moves_waiting_for_turn(live);
        } else {
            services.restarts.start_owed_relaunch(live);
        }
        let is_set_aside = after.is_turn_end_set_aside;
        let is_turn_ending = is_turn_ending && !is_set_aside;
        if is_turn_ending {
            self.close_remaining_commands(&ClaudeCommandOwner::Lead);
        }
        if let Some(running_model) = after.running_model {
            // The pair was mapped for the model the process left, so it is set again for this one.
            if let Some(percent) = live.spawn_bound_legs.auto_compact_percent {
                let (figures, live, model) = (
                    Arc::clone(&services.figures),
                    Arc::clone(live),
                    running_model.clone(),
                );
                tokio::spawn(async move {
                    reapply_claude_compaction_bound(&figures, &live, &model, percent).await;
                });
            }
            lock(&live.settings).running_model = running_model;
        }
        if let Some(run_id) = after.too_long_run {
            services
                .cuts
                .hand_back_too_long_turn(Arc::clone(live), run_id);
        }
        if let Some(run) = after.context_read {
            services.context_readings.request_read(live, run);
        }
        // A server still starting or unread is asked after once per turn, off the session's task.
        if is_turn_ending && live.is_any_mcp_server_unsettled() {
            let live = Arc::clone(live);
            tokio::spawn(async move { live.read_mcp_status().await });
        }
        // Claude Code states each model's spend at every lead `result`, a steer's mid-turn one too.
        if let Some(model_costs) = lead_costs {
            services.exports.result_stated(holder);
            let thread_id = &live.provider_session_id;
            let delivery = &services.delivery;
            delivery
                .price_result(&self.stream, model_costs, lead, thread_id)
                .await;
        }
        is_set_aside
    }

    async fn take_request(&mut self, event: ClaudeInboundRequestEvent) {
        let services = Arc::clone(&self.services);
        let session_id = self.live.session_id;
        let level = self.level();
        let (route, helper_effort) = route_claude_request(
            event,
            &session_id,
            level,
            &mut lock(&services.pauses),
            &mut lock(&services.helpers),
            &mut lock(&services.helper_steers),
        );
        // Answered first, so the report never holds the helper's call back.
        self.take_route(route).await;
        if let Some(helper_effort) = helper_effort {
            self.report_helper_effort(helper_effort).await;
        }
    }

    // Records the effort a helper's own hook reports on its child run, once per run: the first of
    // its hooks once its run is bound, marked on the run's route once the record is taken. A
    // refused run only absorbs the helper's frames.
    async fn report_helper_effort(&self, helper_effort: ClaudeHelperEffort) {
        let start = &self.services.self_started.start;
        let session_id = self.live.session_id;
        let Some((child_run_id, route)) = start
            .routes
            .child_route_for(session_id, &helper_effort.agent_id)
        else {
            return;
        };
        if route.is_refused || route.is_effort_reported {
            return;
        }
        let delivery = InboundDelivery::RunMarker {
            binding: DeliveryBinding {
                binding_id: route.binding_id,
                operation: None,
            },
            marker: RunMarker::EffortReported {
                run_id: child_run_id,
                effort: helper_effort.effort,
            },
        };
        let origin = claude_delivery_origin(
            Some(self.stream.provider_account_id()),
            Some("control_request/hook_callback"),
        );
        if dispatch_delivery(&*start.dispatch, origin, delivery)
            .await
            .is_some()
        {
            start.routes.mark_effort_reported(child_run_id);
        }
    }

    // Answers, holds or hands on one request as its route says; a helper start's, a message
    // target's or a helper wake's check settles into an answer or a hold, taken in its turn, and a
    // send check into an answer. An edit's copy or a command's open, and its answer, are spawned,
    // so the task takes its next arrival meanwhile; the spawned answer ends at its write, failing
    // as any late answer does. A post-tool hook takes its window first, then is answered, and the
    // window's close is spawned.
    async fn take_route(&mut self, route: ClaudeRequestRoute) {
        let services = Arc::clone(&self.services);
        let live = &self.live;
        let session_id = live.session_id;
        let account = &live.admitted_provider_account_id();
        match route {
            ClaudeRequestRoute::CheckHelperStart {
                request_id,
                agent_id,
                helper_call,
            } => {
                let posture = lock(&live.settings).execution_posture.clone();
                let settled = route_helper_start(
                    posture.as_ref(),
                    &services.pauses,
                    &session_id,
                    request_id,
                    agent_id,
                )
                .await;
                // Kept before the hook is answered, so the start it allows finds it; a denied call
                // starts no helper.
                let is_denied = matches!(
                    settled,
                    ClaudeRequestRoute::Answer {
                        answer: ClaudeHookAnswer::Deny { .. },
                        ..
                    }
                );
                if let Some(helper_call) = helper_call
                    && !is_denied
                {
                    self.stream.record_helper_call(helper_call);
                }
                Box::pin(self.take_route(settled)).await;
            }
            ClaudeRequestRoute::CheckMessageTarget {
                request_id,
                agent_id,
                to,
            } => {
                let settled = route_message_target(
                    services.agent_tree_lookup.port().cloned(),
                    &services.pauses,
                    &session_id,
                    request_id,
                    agent_id,
                    to,
                )
                .await;
                Box::pin(self.take_route(settled)).await;
            }
            ClaudeRequestRoute::CheckHelperWake {
                request_id,
                agent_id,
                tool_use_id,
                to,
            } => {
                let settled = route_helper_wake(
                    services.agent_tree_lookup.port().cloned(),
                    &services.pauses,
                    &services.helpers,
                    &session_id,
                    request_id,
                    agent_id.as_deref(),
                    &tool_use_id,
                    &to,
                )
                .await;
                Box::pin(self.take_route(settled)).await;
            }
            ClaudeRequestRoute::CheckPeerSend { request_id, to } => {
                let daemon_inbox = services.inboxes.daemon_inbox_address();
                let registry_folders = async {
                    let accounts = services.provider_account_registry.require_port()?;
                    let folders =
                        read_claude_registry_folders(&services.base_environment, accounts).await?;
                    Ok::<_, Box<dyn Error + Send + Sync>>(folders)
                }
                .boxed();
                let answer = answer_peer_send(ClaudePeerSendCheck {
                    session_id,
                    caller_process_id: live.process_identity.process_id,
                    to: &to,
                    senders: self.stream.turn_senders(),
                    daemon_inbox: daemon_inbox.as_str(),
                    agent_tree: services.agent_tree_lookup.port().cloned(),
                    directory: services.session_directory_lookup.port().cloned(),
                    registry_folders,
                })
                .await;
                answer_claude_request(&*live.channel, &session_id, account, request_id, &answer)
                    .await;
            }
            ClaudeRequestRoute::ForgetHelperCall {
                request_id,
                call_id,
            } => {
                if let Some(call_id) = call_id {
                    self.stream.forget_helper_call(&call_id);
                }
                answer_claude_request(
                    &*live.channel,
                    &session_id,
                    account,
                    request_id,
                    &ClaudeHookAnswer::Pass,
                )
                .await;
            }
            ClaudeRequestRoute::ReadSettingsAgain { request_id } => {
                answer_claude_request(
                    &*live.channel,
                    &session_id,
                    account,
                    request_id,
                    &ClaudeHookAnswer::Pass,
                )
                .await;
                services.ignored_settings.read_again(session_id);
                // Its permissions are resent on their own task, since the send waits on an answer
                // this task reads.
                let controls = Arc::clone(&services.controls);
                let live = Arc::clone(live);
                tokio::spawn(async move { controls.follow_settings_change(&live).await });
            }
            ClaudeRequestRoute::Answer { request_id, answer } => {
                answer_claude_request(&*live.channel, &session_id, account, request_id, &answer)
                    .await;
            }
            ClaudeRequestRoute::CaptureBeforeTool {
                request_id,
                capture: ClaudeToolCapture::Edit(edit),
            } => {
                let edit_checkpoint = services.edit_checkpoint.port().cloned();
                let channel = Arc::clone(&live.channel);
                let account = account.clone();
                tokio::spawn(async move {
                    keep_copy_then_answer(
                        edit_checkpoint.as_ref(),
                        &*channel,
                        &account,
                        request_id,
                        edit,
                    )
                    .await;
                });
            }
            ClaudeRequestRoute::CaptureBeforeTool {
                request_id,
                capture: ClaudeToolCapture::Command(target),
            } => {
                // In before the spawn, so a closer taken next on this task finds it.
                let opening =
                    services
                        .command_windows
                        .begin_open(session_id, live.process_identity, target);
                let command_windows = Arc::clone(&services.command_windows);
                let channel = Arc::clone(&live.channel);
                let account = account.clone();
                tokio::spawn(async move {
                    command_windows
                        .open_then_answer(opening, &*channel, &account, request_id)
                        .await;
                });
            }
            ClaudeRequestRoute::CaptureAfterTool {
                request_id,
                tool_use_id,
                end,
            } => {
                let closing =
                    services
                        .command_windows
                        .take_post_hook(session_id, &tool_use_id, end);
                answer_claude_request(
                    &*live.channel,
                    &session_id,
                    account,
                    request_id,
                    &ClaudeHookAnswer::Pass,
                )
                .await;
                if let Some(closing) = closing {
                    services.command_windows.close(closing);
                }
            }
            ClaudeRequestRoute::Held { helper } => {
                if let Some(helper) = helper {
                    if helper.has_taken_effect {
                        self.report_helper_paused(&helper.agent_id).await;
                    }
                    arm_hold_renewal(
                        &services.scheduler,
                        &services.pauses,
                        &services.self_started.start.slots,
                        &self.stream,
                        session_id,
                        helper.agent_id,
                    );
                }
            }
            ClaudeRequestRoute::CheckBackgroundWork {
                request_id,
                call,
                tool_use_id,
                agent_id,
            } => {
                let answer = answer_background_work_check(
                    &services.shell_lines,
                    &services.background_work,
                    call,
                )
                .await;
                // A pre-tool hook's deny reaches no refusal a closer reads, so the call's note or
                // window is taken here, before Claude Code reads the deny.
                if let (ClaudeHookAnswer::Deny { .. }, Some(tool_use_id)) = (&answer, tool_use_id)
                    && let Some(closing) = services.command_windows.take_refused(
                        session_id,
                        live.process_identity,
                        agent_id,
                        &tool_use_id,
                    )
                {
                    services.command_windows.close(closing);
                }
                answer_claude_request(&*live.channel, &session_id, account, request_id, &answer)
                    .await;
            }
            // A withdrawn helper call starts no helper, whichever of its hooks was withdrawn.
            ClaudeRequestRoute::Withdrawn {
                request_id,
                held_call_id,
            } => {
                if let Some(call_id) = held_call_id {
                    self.stream.forget_helper_call(&call_id);
                }
                self.stream.forget_helper_call_of_request(&request_id);
                let withdrawal = ClaudeInboundRequestEvent::Cancel { request_id };
                Box::pin(self.take_route(ClaudeRequestRoute::Forward(withdrawal))).await;
            }
            ClaudeRequestRoute::Forward(event) => {
                let running_model = lock(&live.settings).running_model.clone();
                let session = ClaudeRequestSession {
                    stream: &self.stream,
                    dialog: claude_dialog_session(live, &running_model),
                    channel: Arc::clone(&live.channel),
                    tool_server_calls: &self.tool_server_calls,
                    tool_servers: live.tool_servers.clone(),
                };
                services.requests.take_request(&session, event).await;
            }
        }
    }

    // Closes the windows of this process's commands `owner` names that no closer reached.
    fn close_remaining_commands(&self, owner: &ClaudeCommandOwner) {
        let windows = &self.services.command_windows;
        let live = &self.live;
        for closing in windows.take_remaining(live.session_id, live.process_identity, owner) {
            windows.close(closing);
        }
    }

    // A helper's pause took effect as its next tool call was held, so its child run is paused.
    async fn report_helper_paused(&self, agent_id: &str) {
        let start = &self.services.self_started.start;
        let session_id = self.live.session_id;
        let Some((child_run_id, route)) = start.routes.child_route_for(session_id, agent_id) else {
            return;
        };
        let delivery = InboundDelivery::RunLifecycle {
            binding: DeliveryBinding {
                binding_id: route.binding_id,
                operation: None,
            },
            change: RunStateReport {
                expected_state: Some(RunState::Pausing),
                ..RunStateReport::new(child_run_id, RunStateEntry::Paused)
            },
            turn_end: None,
            is_daemon_interrupt_end: false,
        };
        let origin = claude_delivery_origin(
            Some(self.stream.provider_account_id()),
            Some("control_request/hook_callback"),
        );
        dispatch_delivery(&*start.dispatch, origin, delivery).await;
    }

    // The process is gone: its MCP server leg ends, what it held is forgotten, its stream's last
    // rows sent, its held tool-server calls settled, or only traced as the daemon stops, and its
    // slot let go unless a close or rewind already took it; a compaction the session's own process
    // ran answers that its binding is lost. An exit nothing asked for restarts the session; a
    // rewind's fork that took the session keeps what it holds, its held calls included.
    async fn end(&self, end: &ClaudeProcessEnd) {
        let services = &self.services;
        let session_id = self.live.session_id;
        let slots = &services.self_started.start.slots;
        // Every process end ends its leg, a superseded one's included, and clears the changes it
        // had yet to take.
        self.live.end_mcp_server_leg();
        services
            .restarts
            .waiting_changes()
            .clear_ended(&self.live)
            .await;
        let held = services
            .delivery
            .end_session(&self.stream, self.live.process_identity)
            .await;
        services.streams.remove(&self.stream);
        services
            .processes
            .remove_exited(session_id, self.live.process_identity);
        // A superseded process's commands end with it; a fork's stay open.
        self.close_remaining_commands(&ClaudeCommandOwner::Process);
        if let Some(socket) = &self.live.messaging_socket {
            ClaudeSessionInboxes::remove_process_socket(session_id, socket).await;
        }
        // Set before the slot is read, so a fork that fails after this finds the exit.
        let exit = self
            .live
            .process_exit
            .get_or_init(|| claude_process_exit_of(end))
            .clone();
        let is_stopped = services.restarts.is_stopped();
        if !is_stopped {
            services.delivery.price_process_end(&self.stream).await;
        }
        services
            .exports
            .process_ended(self.export_holder(), !is_stopped)
            .await;
        let is_superseded = slots
            .live_session(session_id)
            .is_some_and(|held| !Arc::ptr_eq(&held.channel, &self.live.channel));
        if is_superseded {
            return;
        }
        // The session's own process is gone, so a compaction it was running never answers.
        services
            .settlement
            .pending_compactions
            .release_binding(&session_id.to_string());
        if services.restarts.is_stopped() {
            services
                .delivery
                .trace_stop_endings(&self.stream, held)
                .await;
        } else {
            services.delivery.settle_exit(&self.stream, held).await;
        }
        services.idle_sleep.note_process_ended(session_id);
        services.ignored_settings.forget_process(session_id);
        services
            .added_folder_reports
            .forget_process(session_id)
            .await;
        services.requests.forget_session(session_id);
        services.settlement.handshakes.forget_handshake(session_id);
        services.dialogs.forget_session(session_id);
        services.reviewer.forget_session(session_id);
        services.goals.forget_session(session_id);
        services.goal_endings.forget_session(session_id);
        services.interventions.forget_session(session_id);
        services.controls.forget_process(session_id).await;
        lock(&services.prompts).forget_session(session_id);
        lock(&services.pauses).forget_session(&session_id);
        // A copy's start the gone process's helpers held back may start now.
        let admitted =
            lock(&services.helpers).forget_process(&session_id, ClaudeCountedProcess::Session);
        answer_admitted_starts(&session_id, admitted).await;
        if let Some(live) = slots.release_exited(session_id, &self.live.channel) {
            services.restarts.process_exited(live, exit).await;
        }
    }
}

// The task is dropped once it ends: after it handled its process's `Exit` arrival, or when it is
// aborted or panics, so a close waiting on it never waits on a task that is gone.
impl Drop for ClaudeSessionTask {
    fn drop(&mut self) {
        drop(self.live.task_ended.set(()));
    }
}

impl ClaudeSessionArrivalHandler for ClaudeSessionTask {
    fn arrive(&mut self, arrival: ClaudeSessionArrival) -> BoxFuture<'_, ()> {
        async move {
            match arrival {
                ClaudeSessionArrival::Frame(routed) => self.arrive_frame(routed).await,
                ClaudeSessionArrival::Terminal if self.hold.is_holding() => {
                    self.hold_arrival(ClaudeHeldArrival::Terminal).await;
                }
                ClaudeSessionArrival::Terminal => self.take_turn_end().await,
                // A process running another conversation asks the person nothing while it closes.
                ClaudeSessionArrival::Request(_)
                    if self.stream.is_answering_other_conversation() => {}
                ClaudeSessionArrival::Request(event) => self.take_request(event).await,
                // A process that ended before naming a conversation named no other one.
                ClaudeSessionArrival::Exit(end) => {
                    self.take_held_arrivals().await;
                    self.end(&end).await;
                }
                ClaudeSessionArrival::Deliver(delivery) if self.hold.is_holding() => {
                    self.hold_arrival(ClaudeHeldArrival::Deliver(delivery))
                        .await;
                }
                ClaudeSessionArrival::Deliver(delivery) => self.take_delivery(delivery).await,
            }
        }
        .boxed()
    }

    fn next_deadline(&self) -> Option<Instant> {
        let held = self.hold.deadline();
        self.stream.next_deadline().into_iter().chain(held).min()
    }

    fn deadline_reached(&mut self, now: Instant) -> BoxFuture<'_, ()> {
        async move {
            // A resumed process that named no session within the request deadline is unconfirmed.
            if self.hold.deadline().is_some_and(|deadline| deadline <= now) {
                self.settle_unconfirmed_conversation().await;
            }
            self.services.delivery.deliver_due(&self.stream, now).await;
        }
        .boxed()
    }
}
