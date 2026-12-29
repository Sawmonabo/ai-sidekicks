//! A session's routing band: its frame router, usage accountant and terminal gate, kept together on
//! the session's task so no frame routes to an unmetered conversation. The session's conversation
//! is bound at each establishment; each notification is then routed, its usage metered, its
//! context window read, a helper's child run started and ended, a tool server's startup on the
//! session's own conversation reported to its status sink, and every frame the router keeps
//! handed to the frame delivery.

use std::collections::HashSet;

use futures::future::join_all;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::context_window::ContextWindowSource;
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::terminal_emission_gate::TerminalEmissionGate;
use sidekicks_provider::thread_frame_router::{
    ChildRegistrationResult, ChildSpendAttribution, ChildThreadAnnouncement, RoutableProviderFrame,
    ThreadFrameFamilyClass, ThreadFrameRoute, ThreadFrameRouter,
};
use sidekicks_provider::usage_delta_accountant::{
    CumulativeUsageReading, ThreadBaseEstablishment, UsageAxisCounts, UsageDeltaAccountant,
    WindowTelemetry, derive_window_telemetry,
};
use tokio::time::Instant;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{ITEM_COMPLETED_METHOD, TURN_COMPLETED_METHOD};
use crate::compaction::item::hold_codex_compaction_reading;
use crate::delivery::children::activity::HelperTurnEnd;
use crate::delivery::children::{CodexHelperSettings, CodexHelperStart, read_codex_helper_thread};
use crate::delivery::frames::{CodexFrameDelivery, CodexFrameDispatch};
use crate::event_normalizer::classify_codex_frame_family_for_routing;
use crate::mcp::status_list::{ServerScope, StartupReadings};
use crate::run::stopped_helpers::CodexStoppedHelpers;
use crate::service::supervisor::routing::{
    CodexFrameThreads, CodexSpawnedHelper, read_codex_frame_threads,
};
use crate::session::inbound::CodexNotification;
use crate::session::owed_turn_ends::end_owed_codex_helper_turn;
use crate::session::resumed_delivery_hold::CodexResumedDeliveryHold;
use crate::session::state::{CODEX_THREAD_FRAME_ROUTER_CONFIG, CodexSessionRecord};
use crate::thread::view::CodexThreadReading;
use crate::transport::connection::read_codex_object;
use crate::turn_evidence::CodexTurnStatus;

mod servers;
mod usage;

pub(crate) use usage::{CodexMeteredUsage, CodexUsageOwner};

/// Startups on this conversation. Identically named servers can start and finish
/// independently in different environments.
#[derive(Default)]
pub(crate) struct CodexMcpServerStartups {
    round: HashSet<(McpServerName, ServerScope)>,
    // List-only readings are replaceable by a complete snapshot. A startup
    // supersedes just its own registration and carries the provider's error.
    listed: HashSet<(McpServerName, ServerScope)>,
    // Keep each registration's newest notice in arrival order to break severity ties.
    readings: StartupReadings,
}

/// One notification as the frame router sees it, kept whole so a held frame can be delivered once
/// its conversation registers.
#[derive(Clone, Debug)]
pub(crate) struct CodexRoutableFrame {
    notification: CodexNotification,
    family_class: ThreadFrameFamilyClass,
    thread_id: Option<String>,
}

/// What the session's own conversation fills of its context window, read off one usage frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexContextWindowReading {
    /// The conversation the reading is for.
    pub(crate) thread_id: String,
    /// The turn the frame names, if it names one.
    pub(crate) turn_id: Option<String>,
    /// The last request's total against the usable window Codex reports.
    pub(crate) window: WindowTelemetry,
    /// The last request's counts.
    pub(crate) breakdown: UsageAxisCounts,
    /// Whether the last request is the conversation's first, its whole total being that
    /// request's; a resumed or forked conversation's total holds its history's too.
    pub(crate) is_conversation_start: bool,
}

/// What routing one notification produced for the session's task to apply: each delivered frame's
/// dispatch in delivery order, the spend it metered and the context window it read.
#[derive(Default)]
pub(crate) struct CodexRoutedFrames {
    /// The dispatch of each frame handed to the frame delivery, in the order it was delivered.
    pub(crate) dispatches: Vec<CodexFrameDispatch>,
    /// The usage deltas metered, each on its own conversation.
    pub(crate) metered_usage: Vec<CodexMeteredUsage>,
    /// Confirmed child ends that did not pass through the session's turn observer.
    pub(crate) recovered_turns: Vec<(String, String)>,
    /// The session conversation's context-window readings.
    pub(crate) context_windows: Vec<CodexContextWindowReading>,
}

// A helper a spawn item registered, with what its conversation's `thread/read` gave.
struct CodexRegisteredHelper {
    child_thread_id: String,
    attribution: ChildSpendAttribution,
    helper: CodexSpawnedHelper,
    reading: Option<CodexThreadReading>,
}

/// One session's frame router, usage accountant and terminal gate, kept on its task beside its
/// record. The gate outlives each record, since a close covers whichever run is in flight.
pub(crate) struct CodexSessionRouting {
    router: ThreadFrameRouter<CodexRoutableFrame>,
    accountant: UsageDeltaAccountant,
    gate: TerminalEmissionGate,
    /// The hold on a resumed conversation's live notifications until the restart compare writes.
    pub(crate) resumed_delivery_hold: CodexResumedDeliveryHold,
}

impl CodexSessionRouting {
    /// An empty band for one session.
    pub(crate) fn new() -> Self {
        Self {
            router: ThreadFrameRouter::new(
                DESCRIPTOR.provider_id(),
                CODEX_THREAD_FRAME_ROUTER_CONFIG,
            ),
            accountant: UsageDeltaAccountant::new(DESCRIPTOR.provider_id()),
            gate: TerminalEmissionGate::new(),
            resumed_delivery_hold: CodexResumedDeliveryHold::new(),
        }
    }

    /// The session's terminal gate, which its close signals before Codex is asked to stop.
    pub(crate) fn gate(&mut self) -> &mut TerminalEmissionGate {
        &mut self.gate
    }

    /// Binds the session's conversation `thread_id` at an establishment, its usage based as
    /// `establishment` says, and delivers the frames that waited for it. Bases come first, since a
    /// released usage frame meters at once; binding replaces the session's conversation, which is
    /// how a rewind retires the old one.
    pub(crate) async fn bind_session_thread(
        &mut self,
        delivery: &CodexFrameDelivery,
        record: &mut CodexSessionRecord,
        thread_id: String,
        establishment: ThreadBaseEstablishment,
    ) -> CodexRoutedFrames {
        self.accountant
            .establish_thread(thread_id.clone(), establishment);
        // A resumed connection can attach after the servers have already settled.
        record.mcp_server_startups = CodexMcpServerStartups::default();
        if matches!(establishment, ThreadBaseEstablishment::Resume { .. })
            && let Some(producer) = record.on_mcp_server_status.clone()
        {
            servers::list_mcp_servers(record, &producer).await;
        }
        let released = self.router.register_session_thread(thread_id);
        let mut routed = CodexRoutedFrames::default();
        for frame in released {
            routed.extend(
                self.route_notification(delivery, record, frame.notification)
                    .await,
            );
        }
        routed
    }

    /// Binds the session's conversation `thread_id` again after a resume in place, its usage based
    /// on what was already metered on it, since the provider's counter survives a resume, and
    /// delivers the frames that waited for it.
    pub(crate) async fn rebind_session_thread(
        &mut self,
        delivery: &CodexFrameDelivery,
        record: &mut CodexSessionRecord,
        thread_id: String,
    ) -> CodexRoutedFrames {
        let prior_emitted_cumulative = self
            .accountant
            .base_registers(&thread_id)
            .unwrap_or_default();
        self.bind_session_thread(
            delivery,
            record,
            thread_id,
            ThreadBaseEstablishment::Resume {
                prior_emitted_cumulative,
            },
        )
        .await
    }

    /// Moves the session's conversation from `pre_fork_thread_id` onto its fork
    /// `forked_thread_id`, and delivers the frames that waited for the fork. The fork's usage is
    /// based on what was metered on the conversation it left, the only key that spend exists
    /// under, and that conversation's base is let go.
    pub(crate) async fn move_session_thread(
        &mut self,
        delivery: &CodexFrameDelivery,
        record: &mut CodexSessionRecord,
        forked_thread_id: String,
        pre_fork_thread_id: &str,
    ) -> CodexRoutedFrames {
        let prior_emitted_cumulative = self
            .accountant
            .base_registers(pre_fork_thread_id)
            .unwrap_or_default();
        let routed = self
            .bind_session_thread(
                delivery,
                record,
                forked_thread_id,
                ThreadBaseEstablishment::Resume {
                    prior_emitted_cumulative,
                },
            )
            .await;
        self.accountant.release_thread(pre_fork_thread_id);
        routed
    }

    /// Registers again a helper of the session's conversation that an adoption restored, running
    /// or with its newest turn over, beneath the conversation, its usage based on
    /// `prior_emitted_cumulative`, what was already metered on it. Restore the thread's
    /// settings before releasing frames, without starting a second child run.
    pub(crate) async fn restore_helper_thread(
        &mut self,
        delivery: &CodexFrameDelivery,
        record: &mut CodexSessionRecord,
        helper_thread_id: String,
        prior_emitted_cumulative: UsageAxisCounts,
        mut settings: CodexHelperSettings,
    ) -> CodexRoutedFrames {
        let mut routed = CodexRoutedFrames::default();
        let registered = self.router.register_child_thread(helper_announcement(
            helper_thread_id.clone(),
            &record.thread_id,
        ));
        if let ChildRegistrationResult::Registered {
            released_frames, ..
        } = registered
        {
            // Kept only for a helper the router took, and before its held frames are released,
            // so each usage reading among them is metered and names its model.
            self.accountant.establish_thread(
                helper_thread_id.clone(),
                ThreadBaseEstablishment::Resume {
                    prior_emitted_cumulative,
                },
            );
            // Read only for a helper the router took, so a refused one costs no read.
            if settings.model.is_none()
                && let Some(reading) = read_codex_helper_thread(record, &helper_thread_id).await
            {
                settings = CodexHelperSettings::read(&reading);
            }
            record
                .delivery
                .helper_settings
                .insert(helper_thread_id, settings);
            for frame in released_frames {
                routed.extend(
                    self.route_notification(delivery, record, frame.notification)
                        .await,
                );
            }
        }
        routed
    }

    /// Whether the session's routing meters `thread_id` already: its conversation's or a
    /// helper's, so a fork that names it started no new conversation.
    pub(crate) fn is_metered_thread(&self, thread_id: &str) -> bool {
        self.accountant.has_thread(thread_id)
    }

    /// Whether `thread_id` is one of the session's helpers.
    pub(crate) fn is_helper_thread(&self, thread_id: &str) -> bool {
        self.router.child_attribution_for(thread_id).is_some()
    }

    /// The service can route a direct export before the resume hold releases
    /// the spawn. Only an identified root can borrow the lead's run.
    pub(crate) fn needs_helper_match(&self, record: &CodexSessionRecord, thread: &str) -> bool {
        thread != record.thread_id
            && !self.router.projects_on_session(thread)
            && !record.service.is_side_question_thread(thread)
    }

    /// Lets go of the helper on `helper_thread_id` once the session no longer holds it: its router
    /// entry, usage base and model, what the delivery kept of it, and its stop. A helper whose run
    /// is still live is left whole, its run's end being the stop's that found it gone.
    pub(crate) fn let_go_helper(
        &mut self,
        record: &mut CodexSessionRecord,
        stopped_helpers: &CodexStoppedHelpers,
        helper_thread_id: &str,
    ) {
        if record
            .delivery
            .child_run_by_thread_id
            .contains_key(helper_thread_id)
        {
            return;
        }
        self.router.complete_child_thread(helper_thread_id);
        self.accountant.release_thread(helper_thread_id);
        record.delivery.helper_settings.remove(helper_thread_id);
        record.delivery.forget_resting_helper(helper_thread_id);
        stopped_helpers.forget_helper(record.session_id, helper_thread_id);
    }

    /// Admits a conversation the session moved off as the session's own while a command of it
    /// still runs, or stops admitting it once it is let go.
    pub(crate) fn hold_thread(&mut self, thread_id: String, is_held: bool) {
        if is_held {
            self.router.admit_held_thread(thread_id);
        } else {
            self.router.release_held_thread(&thread_id);
        }
    }

    /// Routes one notification of the session and delivers what it releases, each helper an
    /// `item/completed` spawn item names registering beneath the frame's conversation before the
    /// frame itself is routed. Never fails: each delivery reports its own failure.
    pub(crate) async fn route_notification(
        &mut self,
        delivery: &CodexFrameDelivery,
        record: &mut CodexSessionRecord,
        notification: CodexNotification,
    ) -> CodexRoutedFrames {
        let mut routed = CodexRoutedFrames::default();
        let now = Instant::now();
        let Some(notification) = self.resumed_delivery_hold.hold_or_pass(notification, now) else {
            return routed;
        };
        // Only a recognized parent can announce a helper. Held notifications can
        // themselves contain spawns, including at several levels of nesting.
        let mut pending = Vec::new();
        let mut first = Some(notification);
        while let Some(notification) = first.take().or_else(|| pending.pop()) {
            let (frame, spawned_helpers) = CodexRoutableFrame::read(notification);
            let route = self.router.route_frame(&frame, Instant::now());
            if frame.notification.method == ITEM_COMPLETED_METHOD
                && !spawned_helpers.is_empty()
                && matches!(
                    route,
                    ThreadFrameRoute::Project | ThreadFrameRoute::ChildTranscript { .. }
                )
                && let Some(parent) = &frame.thread_id
            {
                let released = self
                    .register_helpers(delivery, record, parent, spawned_helpers)
                    .await;
                for held in released.into_iter().rev() {
                    pending.push(held.notification);
                }
            }
            servers::report_mcp_server_startup(record, &frame).await;
            self.route_frame(delivery, record, &frame, route, &mut routed)
                .await;
        }
        routed
    }

    async fn register_helpers(
        &mut self,
        delivery: &CodexFrameDelivery,
        record: &mut CodexSessionRecord,
        parent_thread_id: &str,
        spawned_helpers: Vec<CodexSpawnedHelper>,
    ) -> Vec<CodexRoutableFrame> {
        let mut released = Vec::new();
        let mut registered = Vec::new();
        for helper in spawned_helpers {
            if let ChildRegistrationResult::Registered {
                child_thread_id,
                attribution,
                released_frames,
            } = self.router.register_child_thread(helper_announcement(
                helper.thread_id.clone(),
                parent_thread_id,
            )) {
                registered.push((child_thread_id, attribution, released_frames, helper));
            }
        }
        // Read together, so a spawn naming several helpers waits one read's bound, not one per
        // helper; a helper already metered or not a subagent starts nothing, so is not read.
        let shared_record: &CodexSessionRecord = record;
        let readings = join_all(
            registered
                .iter()
                .map(|(child_thread_id, attribution, _, _)| {
                    let is_read = matches!(attribution, ChildSpendAttribution::Subagent { .. })
                        && !self.accountant.has_thread(child_thread_id);
                    async move {
                        if is_read {
                            read_codex_helper_thread(shared_record, child_thread_id).await
                        } else {
                            None
                        }
                    }
                }),
        )
        .await;
        for ((child_thread_id, attribution, released_frames, helper), reading) in
            registered.into_iter().zip(readings)
        {
            let spawned = CodexRegisteredHelper {
                child_thread_id,
                attribution,
                helper,
                reading,
            };
            self.start_registered_child(delivery, record, parent_thread_id, spawned)
                .await;
            released.extend(released_frames);
        }
        released
    }

    // A helper registered once: its usage based at zero and, for a subagent, its model kept and its
    // child run started with the path, model and effort its spawn item gives, its names and, where
    // the item names no model, its model from its conversation's `reading`. A repeated announcement
    // keeps the base, since re-basing would meter reported spend again, and starts nothing, since a
    // second start would show the helper twice.
    async fn start_registered_child(
        &mut self,
        delivery: &CodexFrameDelivery,
        record: &mut CodexSessionRecord,
        parent_thread_id: &str,
        spawned: CodexRegisteredHelper,
    ) {
        let CodexRegisteredHelper {
            child_thread_id,
            attribution,
            helper,
            reading,
        } = spawned;
        let child_thread_id = child_thread_id.as_str();
        if self.accountant.has_thread(child_thread_id) {
            report(
                record,
                DriverDiagnosticKind::ThreadDuplicateChildAnnouncement,
                Some(ITEM_COMPLETED_METHOD),
                "duplicate child-thread announcement for an already-registered child; usage base \
                 retained and no second started emission",
                [("childThreadId", Value::from(child_thread_id))],
            );
            return;
        }
        self.accountant
            .establish_thread(child_thread_id.to_owned(), ThreadBaseEstablishment::Fresh);
        let ChildSpendAttribution::Subagent { subagent_id } = &attribution else {
            return;
        };
        let reading = reading.as_ref();
        let mut current =
            reading.map_or_else(CodexHelperSettings::default, CodexHelperSettings::read);
        let launch = current.launched(
            helper.model,
            helper.reasoning_effort,
            helper.multi_agent_version,
        );
        // The launch can still price later usage when the thread has no model
        // snapshot. It cannot establish what later turns were configured to use.
        if current.model.is_none() {
            current.model.clone_from(&launch.model);
        }
        record
            .delivery
            .helper_settings
            .insert(child_thread_id.to_owned(), current);
        let helper_start = CodexHelperStart::new(
            reading.and_then(|reading| reading.agent_nickname.clone()),
            reading.and_then(|reading| reading.agent_role.clone()),
            helper.provider_path,
            helper.ask,
            launch,
            helper.multi_agent_version,
        );
        delivery
            .start_child(
                record,
                child_thread_id,
                parent_thread_id,
                subagent_id,
                helper.call_id.as_deref(),
                helper_start,
            )
            .await;
    }

    // Applies the router's decision to one frame: the session's own and connection-wide frames
    // meter and deliver, the session's own compaction item drawing only its row and the person's
    // compaction's settle, its readings held while it runs. A helper's usage, compactions,
    // asks and rows deliver on its own identity. The router already reported held frames.
    async fn route_frame(
        &mut self,
        delivery: &CodexFrameDelivery,
        record: &mut CodexSessionRecord,
        frame: &CodexRoutableFrame,
        route: ThreadFrameRoute,
        routed: &mut CodexRoutedFrames,
    ) {
        match route {
            ThreadFrameRoute::Project | ThreadFrameRoute::RouteConnectionScoped => {
                // Metered first, so no cumulative counter is passed on as a turn's own.
                let usage = self.meter_usage_frame(record, frame, &route, routed);
                Self::meter_web_search(record, frame, false, routed);
                // Only the session's own conversation fills its meter.
                if let Some(usage) = usage
                    && route == ThreadFrameRoute::Project
                    && let Some(reading) = read_context_window(&usage, &frame.notification.params)
                {
                    let unheld = hold_codex_compaction_reading(&mut record.delivery, reading);
                    routed.context_windows.extend(unheld);
                }
                if route == ThreadFrameRoute::Project
                    && delivery
                        .deliver_compaction_item(
                            record,
                            &frame.notification.method,
                            &frame.notification.params,
                            None,
                            routed,
                        )
                        .await
                {
                    return;
                }
                self.complete_child_on_terminal(delivery, record, frame)
                    .await;
                self.deliver(delivery, record, frame, route, routed).await;
            }
            ThreadFrameRoute::CarveOutUsage {
                ref child_thread_id,
                ..
            } => {
                if let Some(usage) = self.meter_usage_frame(record, frame, &route, routed)
                    && usage.thread_id == *child_thread_id
                {
                    let window = read_context_window(&usage, &frame.notification.params);
                    delivery.deliver_child_window(record, &usage, window).await;
                }
            }
            ThreadFrameRoute::CarveOutInteractiveRequest { .. } => {
                // The parent's pipeline on the helper's own identity; dropping it would hang the
                // helper.
                self.deliver(delivery, record, frame, route, routed).await;
            }
            ThreadFrameRoute::ChildTranscript {
                ref child_thread_id,
            } => {
                if delivery
                    .deliver_compaction_item(
                        record,
                        &frame.notification.method,
                        &frame.notification.params,
                        Some(child_thread_id),
                        routed,
                    )
                    .await
                {
                    return;
                }
                Self::meter_web_search(record, frame, true, routed);
                // A helper's rows go on its child run, which its last turn's end then closes.
                self.deliver(delivery, record, frame, route, routed).await;
                self.complete_child_on_terminal(delivery, record, frame)
                    .await;
            }
            ThreadFrameRoute::HeldPendingRegistration | ThreadFrameRoute::Quarantined => {}
        }
    }

    // Ends the run of a helper whose turn ended. A subagent stays registered with its usage base
    // and model for the session's life, since a later message opens a new own run on it and Codex
    // counts its usage on from where it was; an internal child is let go. A held helper's turn
    // ends as the daemon's instead, its run left waiting on the person.
    async fn complete_child_on_terminal(
        &mut self,
        delivery: &CodexFrameDelivery,
        record: &mut CodexSessionRecord,
        frame: &CodexRoutableFrame,
    ) {
        if frame.notification.method != TURN_COMPLETED_METHOD {
            return;
        }
        let Some(thread_id) = &frame.thread_id else {
            return;
        };
        let Some(turn_members) =
            read_codex_object::<Map<String, Value>>(frame.notification.params.get())
        else {
            return;
        };
        let Some(turn) = turn_members.get("turn") else {
            return;
        };
        if !turn
            .get("status")
            .and_then(Value::as_str)
            .and_then(CodexTurnStatus::read)
            .is_some_and(CodexTurnStatus::is_terminal)
        {
            return;
        }
        // A reconnect can deliver an older terminal frame after a new run
        // has taken the same helper thread. Keep that run and its holds.
        let expected = if let Some(child) = record.delivery.child_run_by_thread_id.get(thread_id) {
            child.hook_turn_id.as_deref()
        } else if let Some(resting) = record.delivery.resting_helper_by_thread_id.get(thread_id) {
            // A turn can finish before the message that identifies its parent.
            // Only that terminal frame may clear the pending start.
            if !record
                .delivery
                .waiting_helper_thread_ids
                .contains(thread_id)
            {
                return;
            }
            resting.hook_turn_id.as_deref()
        } else {
            None
        };
        if expected.is_some() && turn.get("id").and_then(Value::as_str) != expected {
            return;
        }
        if delivery
            .end_held_helper_turn(record, thread_id, &turn_members)
            .await
        {
            return;
        }
        match self.router.child_attribution_for(thread_id).cloned() {
            Some(ChildSpendAttribution::Subagent { .. }) => {
                delivery
                    .complete_child(record, thread_id, &frame.notification.params, &turn_members)
                    .await;
            }
            Some(ChildSpendAttribution::ParentRun) => {
                self.router.complete_child_thread(thread_id);
                self.accountant.release_thread(thread_id);
                record.delivery.helper_settings.remove(thread_id);
            }
            None => {}
        }
    }

    async fn deliver(
        &mut self,
        delivery: &CodexFrameDelivery,
        record: &mut CodexSessionRecord,
        frame: &CodexRoutableFrame,
        route: ThreadFrameRoute,
        routed: &mut CodexRoutedFrames,
    ) {
        let mut dispatch = delivery
            .deliver(record, &mut self.gate, &frame.notification, route)
            .await;
        let recipient = dispatch.helper_receipt.take();
        let endings = std::mem::take(&mut dispatch.helper_endings);
        routed.dispatches.push(dispatch);
        if !endings.is_empty() {
            for (thread, turn) in HelperTurnEnd::verified(record, endings).await {
                record.service.reconcile_turn(&thread, &turn);
                routed.extend(
                    Box::pin(end_owed_codex_helper_turn(
                        self, delivery, record, &thread, &turn,
                    ))
                    .await,
                );
                routed.recovered_turns.push((thread, turn.id));
            }
        }
        if let Some(receipt) = recipient {
            // The recipient's held frames can include another message at the next depth.
            routed.extend(Box::pin(self.restore_recipient(delivery, record, *receipt)).await);
        }
    }
}

impl CodexMcpServerStartups {
    /// Servers listed or reported since the conversation was bound.
    pub(crate) fn server_names(&self) -> impl Iterator<Item = &McpServerName> {
        self.readings.keys()
    }
}

impl CodexRoutableFrame {
    // The frame, with the helpers its spawn item names, read in one parse.
    fn read(notification: CodexNotification) -> (Self, Vec<CodexSpawnedHelper>) {
        let CodexFrameThreads {
            thread_id,
            spawned_helpers,
        } = read_codex_frame_threads(&notification.method, &notification.params);
        let frame = Self {
            family_class: classify_codex_frame_family_for_routing(&notification.method),
            thread_id,
            notification,
        };
        (frame, spawned_helpers)
    }
}

impl RoutableProviderFrame for CodexRoutableFrame {
    fn raw_wire_type(&self) -> &str {
        &self.notification.method
    }

    fn family_class(&self) -> ThreadFrameFamilyClass {
        self.family_class
    }

    fn thread_id(&self) -> Option<&str> {
        self.thread_id.as_deref()
    }
}

impl CodexRoutedFrames {
    /// Appends what routing later frames produced, after what this holds.
    pub(crate) fn extend(&mut self, later: Self) {
        self.dispatches.extend(later.dispatches);
        self.metered_usage.extend(later.metered_usage);
        self.recovered_turns.extend(later.recovered_turns);
        self.context_windows.extend(later.context_windows);
    }
}

// The router's announcement of a helper beneath `parent_thread_id`; a helper's own id is its
// conversation's.
fn helper_announcement(
    helper_thread_id: String,
    parent_thread_id: &str,
) -> ChildThreadAnnouncement {
    ChildThreadAnnouncement {
        subagent_id: Some(helper_thread_id.clone()),
        child_thread_id: helper_thread_id,
        declared_parent_thread_id: Some(parent_thread_id.to_owned()),
        waiting_call_id: None,
    }
}

/// The members of a usage frame the window reading takes.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContextWindowFrame {
    token_usage: Option<ContextWindowUsage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContextWindowUsage {
    model_context_window: Option<u64>,
}

// The last request's total against the usable window the frame reports; a frame missing either
// count gives no reading, never a guessed figure.
fn read_context_window(
    usage: &CumulativeUsageReading,
    params: &RawValue,
) -> Option<CodexContextWindowReading> {
    let window_max_tokens = read_codex_object::<ContextWindowFrame>(params.get())?
        .token_usage?
        .model_context_window
        .filter(|window| *window > 0)?;
    let breakdown = usage.declared_per_turn?;
    let window_used_tokens = breakdown.total?;
    Some(CodexContextWindowReading {
        thread_id: usage.thread_id.clone(),
        turn_id: usage.named_turn_id.clone(),
        window: derive_window_telemetry(
            ContextWindowSource::ProviderReported,
            Some(window_used_tokens),
            Some(window_max_tokens),
            false,
        ),
        breakdown,
        is_conversation_start: usage.cumulative.total == Some(window_used_tokens),
    })
}

// Reports one routing diagnostic about the session.
fn report<const FIELDS: usize>(
    record: &CodexSessionRecord,
    kind: DriverDiagnosticKind,
    raw_wire_type: Option<&str>,
    disposition_reason: &str,
    details: [(&str, Value); FIELDS],
) {
    let mut details: Map<String, Value> = details
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    details.insert(
        "sessionId".to_owned(),
        Value::from(record.session_id.to_string()),
    );
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: Some(record.provider_account_id.clone()),
        kind,
        raw_wire_type: raw_wire_type.map(str::to_owned),
        disposition_reason: disposition_reason.to_owned(),
        details,
    });
}

#[cfg(test)]
mod tests;
