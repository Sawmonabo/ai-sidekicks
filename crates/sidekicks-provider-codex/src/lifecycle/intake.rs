//! One session's task processes frames and calls in arrival order. It records usage before
//! retiring each turn's routes and waits for space in the recorder so no charge is lost.

use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::usage_sink::{MeteredUsage, UsageSink};
use sidekicks_std::unix_time::read_unix_time_ms;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::app_server_protocol::{
    SKILLS_CHANGED_METHOD, THREAD_SETTINGS_UPDATED_METHOD, TURN_COMPLETED_METHOD,
    TURN_STARTED_METHOD,
};
use crate::delivery::failure_cause::settle_window_cuts;
use crate::lifecycle::CodexDriverParts;
use crate::lifecycle::intake::routed_frames::{CodexRoutedFramesIntake, apply_codex_routed_frames};
use crate::notification_routing::{CodexRoutedFrames, CodexSessionRouting};
use crate::output_speed::observe_codex_output_speed_frame;
use crate::pricing::{CodexBilling, CodexRecorderPricing, CodexRegion};
use crate::run::self_started_turns::open_codex_self_started_turn;
use crate::run::turn_end_waiters::{CodexRecordExit, CodexTurnEndWaiters};
use crate::server_requests::{CodexInboundServerRequest, CodexServerRequestDecision};
use crate::service::supervisor::{CodexAccountTimeline, CodexService, CodexServiceId};
use crate::session::calls::{CodexSessionTask, run_codex_session_call};
use crate::session::context_reading::{CodexContextStart, CodexSessionContextReadings};
use crate::session::controls::observe_codex_reasoning_effort;
use crate::session::inbound::{
    CodexAccountMove, CodexNotification, CodexSessionCall, CodexSessionInbound,
    CodexSessionInboundHandler, CodexSessionInboundReceiver, drain_codex_session_inbound,
};
use crate::session::level_fallback::follow_owed_fallback_level;
use crate::session::lifecycle_call::CodexLifecycleCall;
use crate::session::slots::{CodexSessionLetGo, let_go_codex_session};
use crate::session::state::CodexSessionRecord;
use crate::session::thread_turns::{CodexSettledTurn, CodexThreadTurns, TurnFrame};
use crate::telemetry::exported_response::CodexExportedResponse;
use crate::telemetry::placement::join::CodexSessionTurn;
use crate::telemetry::turn_costs::TurnCosts;
use crate::thread::permission_profiles;
use crate::transport::connection::{CodexForgottenRequest, read_codex_object};
use crate::transport::diagnostics::{CodexDeliveryPort, CodexTransportDiagnostic};

mod controls;
mod exported_responses;
pub(crate) mod routed_frames;

/// How many batches of metered spend a session's recorder holds while its sink is busy; past
/// that the session's task waits for room.
pub(super) const USAGE_RECORDER_QUEUE: usize = 256;

/// A session's usage recorder ended while its session still metered spend.
#[derive(Debug, thiserror::Error)]
#[error("the usage recorder ended, so {lost} metered deltas were not recorded")]
struct UsageRecorderEnded {
    lost: usize,
}

/// One session's task: its record until it is let go, its routing band and its turn waits.
pub(crate) struct CodexSessionIntake {
    session_id: SessionId,
    record: Option<CodexSessionRecord>,
    routing: CodexSessionRouting,
    waiters: CodexTurnEndWaiters,
    parts: Arc<CodexDriverParts>,
    context_readings: CodexSessionContextReadings,
    // The live turn of each thread the session's stream carries, whose settle feeds its launch's
    // export status and which an exported response is filed on.
    thread_turns: CodexThreadTurns,
    // Native responses without a turn id can match a named stream reading in either order.
    helper_requests: exported_responses::HelperRequests,
    // Meter readings in order with payment changes, including late handovers.
    usage_recorder: Option<mpsc::Sender<UsageRecorderItem>>,
    // The service context that survives releasing this session's last record.
    released_place: CodexReleasedPlace,
}

// Record a batch using its live or released service, or acknowledge a payer boundary.
enum UsageRecorderItem {
    Usage {
        batch: Vec<MeteredUsage>,
        account: ProviderAccountId,
        service: Arc<CodexService>,
        folder: PathBuf,
        sink: Arc<dyn UsageSink>,
    },
    Released {
        batch: Vec<MeteredUsage>,
        sink: Arc<dyn UsageSink>,
        place: CodexReleasedPlace,
    },
    BeforeMove(oneshot::Sender<()>),
}

// Keep the original billing context without extending a service's life.
#[derive(Clone)]
struct CodexReleasedPlace {
    service: Weak<CodexService>,
    service_id: CodexServiceId,
    accounts: CodexAccountTimeline,
    turns: Arc<std::sync::OnceLock<TurnCosts>>,
    folder: PathBuf,
}

impl CodexReleasedPlace {
    // Where `record`'s rows are priced.
    fn of(record: &CodexSessionRecord) -> Self {
        Self {
            service: Arc::downgrade(&record.service),
            service_id: record.service.id(),
            accounts: record.service.account_timeline(),
            turns: Arc::clone(&record.service.dependencies().exports.turn_costs),
            folder: record.thread_settings.working_directory.clone(),
        }
    }
}

impl CodexDriverParts {
    fn publish_session(self: &Arc<Self>, record: &CodexSessionRecord) {
        if self.views.show(record) {
            self.watch_limits(record, false);
            self.provider_commands.refresh(record.session_id);
        }
    }

    // A confirmed payer can list skills and disable an enabled preference even
    // when its Daybreak access is still absent after the login hold.
    async fn publish_login(self: &Arc<Self>, record: &mut CodexSessionRecord) {
        record.observe_daybreak().await;
        self.views.show(record);
        self.watch_limits(record, true);
        self.provider_commands.refresh(record.session_id);
    }
}

impl CodexSessionIntake {
    /// Publishes the session's live view and any fallback level before its opening returns,
    /// then creates its task with the current routing and context readings.
    pub(crate) fn new(
        mut record: CodexSessionRecord,
        routing: CodexSessionRouting,
        parts: Arc<CodexDriverParts>,
        context_start: CodexContextStart,
    ) -> Self {
        parts.publish_session(&record);
        follow_owed_fallback_level(&parts, &mut record);
        let session_id = record.session_id;
        let released_place = CodexReleasedPlace::of(&record);
        Self {
            session_id,
            record: Some(record),
            routing,
            waiters: CodexTurnEndWaiters::default(),
            parts,
            context_readings: CodexSessionContextReadings::new(session_id, context_start),
            thread_turns: CodexThreadTurns::default(),
            helper_requests: exported_responses::HelperRequests::default(),
            usage_recorder: None,
            released_place,
        }
    }

    /// Applies what the session's opening released, then drains its queue through closure.
    pub(crate) async fn run(
        mut self,
        receiver: CodexSessionInboundReceiver,
        routed: CodexRoutedFrames,
    ) {
        self.apply(routed).await;
        self.settle().await;
        drain_codex_session_inbound(receiver, &mut self).await;
    }

    // What applying a delivery's report acts through, borrowed from the driver's parts.
    fn routed_frames_intake(parts: &CodexDriverParts) -> CodexRoutedFramesIntake<'_> {
        CodexRoutedFramesIntake {
            ports: &parts.ports,
            engine: &parts.engine,
            run_routes: &parts.run_routes,
            run_control: &parts.run_control,
            config_forks: &parts.config_forks,
            delivery: &parts.delivery,
            peer_messages: &parts.peer_messages,
        }
    }

    // What a delivery reported, applied in delivery order; the session's context reading
    // published from each usage report, and the spend it metered recorded.
    async fn apply(&mut self, mut routed: CodexRoutedFrames) {
        let Some(record) = self.record.as_mut() else {
            return;
        };
        settle_window_cuts(
            &mut routed,
            CodexSessionTask {
                record,
                routing: &mut self.routing,
                waiters: &mut self.waiters,
                context_readings: &self.context_readings,
            },
            &self.parts.calls.forks,
        )
        .await;
        let parts = &self.parts;
        for reading in &routed.context_windows {
            self.context_readings.publish_report(parts, record, reading);
        }
        // A metered delta is a request its thread's live turn made, or the turn that settled
        // before its reading was released, whose export check is armed again; a replay or a
        // reading that changed nothing meters none.
        for usage in &routed.metered_usage {
            if let Some(settled) = self.thread_turns.request_made(&usage.delta) {
                arm_export_check(record, &settled);
            }
        }
        let recovered = std::mem::take(&mut routed.recovered_turns);
        let usage =
            apply_codex_routed_frames(&Self::routed_frames_intake(parts), record, routed).await;
        for reading in &usage {
            self.observe_helper_stream(reading).await;
        }
        self.record_usage(usage).await;
        for (thread, turn) in recovered {
            let settled = self.thread_turns.settle(thread, turn);
            self.settle_turn(settled);
        }
    }

    // Hands `usage` to the session's recorder, which records each delta in metering order on the
    // driver's tasks; a full queue holds the session's task until it has room, so nothing is
    // dropped. The sink stops a run past its limit on a task of its own, so it never waits on
    // this one.
    async fn record_usage(&mut self, usage: Vec<MeteredUsage>) {
        if usage.is_empty() {
            return;
        }
        // Before the usage service registers its record there is nothing to record into.
        let Some(sink) = self.parts.ports.usage.port().map(Arc::clone) else {
            return;
        };
        let item = match &self.record {
            Some(record) => UsageRecorderItem::Usage {
                batch: usage,
                account: record.provider_account_id.clone(),
                service: Arc::clone(&record.service),
                folder: record.thread_settings.working_directory.clone(),
                sink,
            },
            None => UsageRecorderItem::Released {
                batch: usage,
                place: self.released_place.clone(),
                sink,
            },
        };
        self.send_to_recorder(item).await;
    }

    // Sends `item` to the session's recorder, opening it first; one the recorder can no longer
    // take is reported with the deltas or charges it held.
    async fn send_to_recorder(&mut self, item: UsageRecorderItem) {
        let report = self.compose_usage_report();
        let recorder = self
            .usage_recorder
            .get_or_insert_with(|| Self::open_recorder(&self.parts, report.clone()));
        if let Err(refused) = recorder.send(item).await {
            let lost = match refused.0 {
                UsageRecorderItem::Usage { batch, .. }
                | UsageRecorderItem::Released { batch, .. } => batch.len(),
                UsageRecorderItem::BeforeMove(_) => 0,
            };
            report(Box::new(UsageRecorderEnded { lost }));
        }
    }

    // How the recorder reports a failure: as a failed usage delivery of the session, under the
    // account its record runs on.
    fn compose_usage_report(
        &self,
    ) -> impl Fn(Box<dyn Error + Send + Sync>) + Clone + Send + Sync + use<> {
        let provider_account_id = self
            .record
            .as_ref()
            .map(|record| record.provider_account_id.clone());
        let session_id = self.session_id;
        move |error: Box<dyn Error + Send + Sync>| {
            CodexTransportDiagnostic::PortDeliveryFailed {
                provider_account_id: provider_account_id.clone(),
                port: CodexDeliveryPort::Usage,
                session_id: Some(session_id),
                error,
            }
            .report();
        }
    }

    // Record each batch and acknowledge each payer boundary in order.
    fn open_recorder(
        parts: &CodexDriverParts,
        report: impl Fn(Box<dyn Error + Send + Sync>) + Send + Sync + 'static,
    ) -> mpsc::Sender<UsageRecorderItem> {
        let (sender, mut items) = mpsc::channel::<UsageRecorderItem>(USAGE_RECORDER_QUEUE);
        let mut pricing = CodexRecorderPricing::new(Arc::clone(&parts.pricing));
        parts.tasks.spawn(async move {
            while let Some(item) = items.recv().await {
                match item {
                    UsageRecorderItem::Usage {
                        batch,
                        account,
                        service,
                        folder,
                        sink,
                    } => {
                        pricing
                            .record(&*sink, batch, &account, &service, &folder, &report)
                            .await;
                    }
                    UsageRecorderItem::Released { batch, place, sink } => {
                        let region = pricing
                            .read_released_region(
                                &place.service,
                                place.service_id,
                                &place.folder,
                                &report,
                            )
                            .await;
                        let billing = CodexBilling {
                            accounts: &place.accounts,
                            turns: place.turns.get(),
                            region: CodexRegion::Known(region),
                        };
                        pricing
                            .record_at(&*sink, batch, None, billing, &report)
                            .await;
                    }
                    UsageRecorderItem::BeforeMove(recorded) => {
                        let _gone = recorded.send(());
                    }
                }
            }
        });
        sender
    }

    // Do not publish a service login until all prior spend and this queue's binding
    // are durable. A failed write leaves the last recorded payer on the conversation.
    async fn move_account(&mut self, account_move: CodexAccountMove) {
        if self
            .record
            .as_ref()
            .is_none_or(|record| record.service.id() != account_move.service)
        {
            let _gone = account_move
                .moved
                .send(Err(crate::account::switch::changed_service()));
            return;
        }
        // Keep the write on this task. LetGo closes the receiver before releasing the record,
        // so a detached move can bypass this queue as soon as the next item starts.
        if self.usage_recorder.is_some() {
            let (recorded, before_move) = oneshot::channel();
            self.send_to_recorder(UsageRecorderItem::BeforeMove(recorded))
                .await;
            // An ended recorder has no remaining writes to order ahead of this move.
            let _ended = before_move.await;
        }
        let Some(record) = &mut self.record else {
            return;
        };
        let previous = record.provider_account_id.clone();
        let binding_id = record.binding_id.clone();
        let thread = record.thread_id.clone();
        let parts = Arc::clone(&self.parts);
        account_move
            .land(
                previous,
                binding_id,
                Some((&*parts.engine, &thread)),
                &*parts.runtime_bindings,
                &parts.ports.session_account_moves,
                |account, confirmed| {
                    let record = self
                        .record
                        .as_mut()
                        .expect("the queue owns the live record");
                    let changed = record.provider_account_id != *account;
                    if confirmed {
                        record.provider_account_id.clone_from(account);
                    }
                    record.invalidate_daybreak();
                    parts.views.show(record);
                    parts.provider_commands.discard_listing(record.session_id);
                    record.inbound.confirm_binding(confirmed);
                    self.refresh_account_tools(changed);
                },
            )
            .await;
        let Some(record) = &mut self.record else {
            return;
        };
        if record.inbound.held_binding().is_some() {
            return;
        }
        // The login queues this move before releasing its hold. Keep the session
        // queue free while the switch finishes, then recheck this exact connection.
        let dependencies = record.service.dependencies();
        if record.service.uses_handed_login()
            && let Some(mut held) = dependencies.switching.held_login()
            && let Ok(connection) = record.service.connection()
        {
            let account = record.provider_account_id.clone();
            let inbound = record.inbound.clone();
            dependencies.tasks.spawn(async move {
                if held.wait_for(|count| *count == 0).await.is_ok() {
                    let _closed = inbound.push(CodexSessionInbound::Lifecycle(
                        CodexLifecycleCall::LoginRestored {
                            refresh_tools: false,
                            account,
                            connection,
                        },
                    ));
                }
            });
        } else {
            self.parts.publish_login(record).await;
        }
    }

    // A confirmed login on the same account can replace a retired grant. An intervening
    // fork may already have installed the new grant on this conversation.
    fn refresh_account_tools(&mut self, account_changed: bool) {
        let Some(record) = self.record.as_mut() else {
            return;
        };
        if !account_changed && !record.mcp_proxy().is_some_and(|proxy| proxy.is_retired()) {
            return;
        }
        if let Some(proxy) = record.mcp_proxy() {
            proxy.leave_account();
        }
        if record.service.is_coming_back() {
            record.is_config_fork_owed = true;
        } else {
            self.parts.config_forks.owe(record);
        }
    }

    // The waits each item may have answered settled, the record's view shown as it stands, and a
    // level Codex fell back to handed to the daemon's follow.
    async fn settle(&mut self) {
        if let Some(record) = &mut self.record {
            if let Some(kept_turns) = record.pending_context_cut.take() {
                self.context_readings
                    .restore_after_cut(&self.parts, kept_turns)
                    .await;
            }
            self.waiters.settle(record);
            self.parts.publish_session(record);
            follow_owed_fallback_level(&self.parts, record);
            self.context_readings
                .publish_settings_change(&self.parts, record);
            self.context_readings
                .publish_compacting(&self.parts, record.delivery.compaction_item.is_some());
        }
    }

    async fn handle_frame(&mut self, frame: CodexNotification) {
        let method = frame.method.as_str();
        let params = frame.params.as_ref();
        let parts = Arc::clone(&self.parts);
        // Before a side question's divert, so its copy's turns are known too.
        let settled = self.thread_turns.observe(method, params, Instant::now());
        if let Some(owner) = &self.record
            && let Some(diverted) = parts.side_questions.divert(owner, method, params)
        {
            if let Some(usage) = diverted.usage {
                // The copy's turn made the request, so its settle below arms an export check.
                if let (Some(settled), Some(record)) =
                    (self.thread_turns.request_made(&usage.delta), &self.record)
                {
                    arm_export_check(record, &settled);
                }
                self.record_usage(vec![usage]).await;
            }
            self.settle_turn(settled);
            return;
        }
        let Some(record) = self.record.as_mut() else {
            self.settle_turn(settled);
            return;
        };
        open_codex_self_started_turn(
            &mut CodexSessionTask {
                record,
                routing: &mut self.routing,
                waiters: &mut self.waiters,
                context_readings: &self.context_readings,
            },
            &parts.calls.runs,
            &parts.self_started,
            method,
            params,
        )
        .await;
        if method == TURN_STARTED_METHOD
            && let Some(start) = read_codex_object::<TurnFrame>(params.get())
            && start.thread_id.as_deref() == Some(record.thread_id.as_str())
            && let Some(turn) = start.turn
            && let Some(turn_id) = self.thread_turns.live_turn(&record.thread_id)
            && turn.id.as_deref() == Some(turn_id)
        {
            let binding_id = record
                .active_turn_run(turn_id)
                .and_then(|run_id| parts.run_routes.binding_for(run_id))
                .map(|binding| binding.binding_id)
                .or_else(|| record.binding_id.clone());
            record.service.dependencies().exports.turn_started(
                record.service.id(),
                CodexSessionTurn {
                    session_id: record.session_id,
                    thread_id: record.thread_id.clone(),
                    turn_id: turn_id.to_owned(),
                    binding_id,
                    native_started_at_ms: turn
                        .started_at
                        .and_then(|seconds| seconds.checked_mul(1_000)),
                    started_at_ms: read_unix_time_ms(),
                    ended_at_ms: None,
                    memory: record.thread_settings.effective_auto_memory(),
                },
            );
        }
        if method == SKILLS_CHANGED_METHOD {
            if let Some(packs) = parts.ports.session_packs.port() {
                packs.skills_changed();
            }
            parts.provider_commands.refresh(self.session_id);
        }
        observe_codex_session_frame(record, method, params);
        if method == THREAD_SETTINGS_UPDATED_METHOD
            && read_codex_object::<TurnFrame>(params.get())
                .and_then(|frame| frame.thread_id)
                .is_some_and(|thread| thread == record.thread_id)
        {
            record.observe_daybreak().await;
        }
        for settled in observe_codex_output_speed_frame(record, method, params) {
            parts.run_start.record_settled_output_speed(settled).await;
        }
        let routed = self
            .routing
            .route_notification(&parts.delivery, record, frame)
            .await;
        self.apply(routed).await;
        // After the frames its completion released apply, so their readings count toward it.
        self.settle_turn(settled);
    }

    // A turn a frame settled: its settle, as it stands once its released frames applied, goes to
    // the export status and ends its place in the launch's joins.
    fn settle_turn(&mut self, settled: Option<CodexSettledTurn>) {
        let (
            Some(CodexSettledTurn {
                thread_id, turn_id, ..
            }),
            Some(record),
        ) = (settled, &self.record)
        else {
            return;
        };
        if let Some(settled) = self.thread_turns.hand_off_settled(&thread_id, &turn_id) {
            arm_export_check(record, &settled);
            if thread_id == record.thread_id {
                record.service.dependencies().exports.turn_ended(
                    record.service.id(),
                    record.session_id,
                    &thread_id,
                    &turn_id,
                    read_unix_time_ms(),
                );
            }
        }
    }

    // Lets the record go on the task: its routes, waits and conversation, then its place on every
    // service it was attached to and its view.
    async fn let_go(&mut self, exit: CodexRecordExit) {
        let Some(mut record) = self.record.take() else {
            return;
        };
        // A card may have finished admission after close began. No later ask can attach
        // to this record once the queue has reached its retirement.
        self.parts.hand_off.release_cards(self.session_id);
        // No change of a session let go ends, so each one still open settles unread.
        self.parts
            .delivery
            .settle_open_file_changes_unread(&mut record, None);
        // Preserve the service and folder that priced this session's last turn.
        self.released_place = CodexReleasedPlace::of(&record);
        if let Some(turn_id) = self.thread_turns.live_turn(&record.thread_id) {
            let exports = &record.service.dependencies().exports;
            exports.turn_ended(
                record.service.id(),
                self.session_id,
                &record.thread_id,
                turn_id,
                read_unix_time_ms(),
            );
        }
        let parts = &self.parts;
        let_go_codex_session(
            &record,
            exit,
            &CodexSessionLetGo {
                run_routes: &parts.run_routes,
                release: &parts.release,
                pending_compactions: &parts.pending_compactions,
                provider_commands: &parts.provider_commands,
            },
        )
        .await;
        parts.establishment.let_go_service_process(self.session_id);
        if parts.independent_agent.is_none() {
            record.service.detach_session(&record.inbound);
            for service in parts.registry.services() {
                service.detach_session(&record.inbound);
            }
        }
        // No turn of a record that left will end, so nothing waits on one, nor its compaction.
        self.waiters.abandon(self.session_id, exit);
        self.context_readings.publish_compacting(parts, false);
        parts.views.remove(self.session_id);
    }
}

impl CodexSessionInboundHandler for CodexSessionIntake {
    fn frame(&mut self, frame: CodexNotification) -> BoxFuture<'_, ()> {
        async move {
            self.handle_frame(frame).await;
            self.settle().await;
        }
        .boxed()
    }

    fn ask(
        &mut self,
        request: CodexInboundServerRequest,
        decision: oneshot::Sender<Result<CodexServerRequestDecision, DriverError>>,
    ) -> BoxFuture<'_, ()> {
        async move {
            // A record let go refuses the ask through its dropped decision.
            if let Some(record) = &self.record {
                self.parts.ask_intake.take(record, request, decision).await;
            }
        }
        .boxed()
    }

    fn asks_withdrawn(&mut self, dropped: Vec<CodexForgottenRequest>) -> BoxFuture<'_, ()> {
        async move {
            // A record let go took its asks' cards with it.
            let Some(record) = &self.record else {
                return;
            };
            for request in dropped {
                self.parts.hand_off.withdraw(
                    self.session_id,
                    record.provider_account_id.clone(),
                    &request.request_id,
                    request.ask_kind,
                );
            }
        }
        .boxed()
    }

    fn held_thread(&mut self, thread_id: String, is_held: bool) {
        self.routing.hold_thread(thread_id, is_held);
    }

    fn side_question_released(&mut self, thread_id: String) {
        // The copy's stopped turn's completion reaches no session, so its turn ends here.
        self.thread_turns.end_live_turn(&thread_id);
    }

    fn call(&mut self, call: CodexSessionCall) -> BoxFuture<'_, ()> {
        async move {
            if let CodexSessionCall::DropTurns { service, .. } = &call {
                if self
                    .record
                    .as_ref()
                    .is_none_or(|record| record.service.id() != *service)
                {
                    return;
                }
                // The process that ran the session's turns ended, so none of them settles.
                let ended_at_ms = read_unix_time_ms();
                let live_turns: Vec<(String, String)> =
                    self.thread_turns.take_live_turns().collect();
                for (thread_id, turn_id) in live_turns {
                    if let Some(record) = &self.record {
                        let exports = &record.service.dependencies().exports;
                        exports.turn_ended(
                            record.service.id(),
                            record.session_id,
                            &thread_id,
                            &turn_id,
                            ended_at_ms,
                        );
                    }
                }
            }
            // A dropped reply tells the caller the record is gone.
            let Some(record) = self.record.as_mut() else {
                return;
            };
            if let CodexSessionCall::ResumeInPlace { resume, .. } = &call
                && resume.released.is_some()
            {
                // A move has already detached these threads from the old service. Its
                // later withdrawal can no longer find this session, even for live helpers.
                self.parts.hand_off.release_cards(self.session_id);
            }
            let parts = Arc::clone(&self.parts);
            let routed = Box::pin(run_codex_session_call(
                call,
                &mut CodexSessionTask {
                    record,
                    routing: &mut self.routing,
                    waiters: &mut self.waiters,
                    context_readings: &self.context_readings,
                },
                &parts.calls,
            ))
            .await;
            self.apply(routed).await;
            self.settle().await;
        }
        .boxed()
    }

    fn lifecycle(&mut self, call: CodexLifecycleCall) -> BoxFuture<'_, ()> {
        async move {
            Box::pin(self.handle_lifecycle(call)).await;
            self.settle().await;
        }
        .boxed()
    }

    fn account_moved(&mut self, account_move: CodexAccountMove) -> BoxFuture<'_, ()> {
        self.move_account(account_move).boxed()
    }

    fn exported_responses(&mut self, exported: Vec<CodexExportedResponse>) -> BoxFuture<'_, ()> {
        self.price_exported_responses(exported).boxed()
    }

    fn next_deadline(&self) -> Option<Instant> {
        let record = self.record.as_ref()?;
        record
            .delivery
            .next_deadline()
            .into_iter()
            .chain(self.routing.resumed_delivery_hold.next_deadline())
            .min()
    }

    fn deadline_reached(&mut self, now: Instant) -> BoxFuture<'_, ()> {
        async move {
            self.routing.resumed_delivery_hold.expire(now);
            if let Some(record) = self.record.as_mut() {
                self.parts.delivery.deliver_due(record, now).await;
            }
        }
        .boxed()
    }
}

/// Reads into `record` what a frame of its conversation says of the session before the frame is
/// routed: a turn's end remembered as settled, a settings change's reasoning effort and permission
/// profile.
pub(crate) fn observe_codex_session_frame(
    record: &mut CodexSessionRecord,
    method: &str,
    params: &RawValue,
) {
    match method {
        TURN_COMPLETED_METHOD => {
            if let Some(turn_id) = read_ended_turn_id(record, params) {
                record.remember_settled_turn(turn_id);
            }
        }
        THREAD_SETTINGS_UPDATED_METHOD => {
            observe_codex_reasoning_effort(record, method, params);
            let level = record.effective_level();
            if permission_profiles::has_permission_drift(
                &mut record.permission_profiles,
                &record.thread_id,
                level,
                &record.thread_settings,
                params,
            ) {
                record.is_config_fork_owed = true;
            }
        }
        _ => {}
    }
}

// The turn a `turn/completed` of the session's own conversation ended.
fn read_ended_turn_id(record: &CodexSessionRecord, params: &RawValue) -> Option<String> {
    let frame = read_codex_object::<TurnFrame>(params.get())?;
    if frame.thread_id.as_deref() != Some(record.thread_id.as_str()) {
        return None;
    }
    frame.turn?.id.filter(|turn_id| !turn_id.is_empty())
}

// Hands `settled` to its launch's export status, which arms a check where the turn made a request.
fn arm_export_check(record: &CodexSessionRecord, settled: &CodexSettledTurn) {
    record.service.dependencies().exports.turn_settled(
        record.service.id(),
        record.session_id,
        settled.made_request,
        settled.started_at,
    );
}
