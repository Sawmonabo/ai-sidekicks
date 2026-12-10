//! A Codex session the tests drive as its task would: a record on a scripted service with its
//! routing band and waits, a recording run engine, a binding store on a real database, and each
//! item of the session's queue handed to the test, which handles it the way the session's task
//! does.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::record::Record;
use sidekicks_provider::background_work::BackgroundWorkForms;
use sidekicks_provider::compaction_wait::PendingCompactionRegistry;
use sidekicks_provider::driver::DriverServices;
use sidekicks_provider::driver::attachments::{AttachmentResolver, ProviderAttachment};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::ports::{
    DriverPorts, ProcessGoneListener, SessionRelaunchListener,
};
use sidekicks_provider::driver::run_control::{DaemonTurnBindingResolver, RunToolBoundary};
use sidekicks_provider::driver::schema::schema_parts;
use sidekicks_provider::driver::session_control::{CreateSessionParams, SessionAccountPin};
use sidekicks_provider::driver::test_registry::{
    RecordedQueue, new_agent_id, new_session_id, test_driver_services,
};
use sidekicks_provider::port::question::ProviderQuestion;
use sidekicks_provider::port::reviewer_denial::ReviewerDenialPort;
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::port::run_host::test_host::RecordingRunEngine;
use sidekicks_provider::pricing::live::LivePricing;
use sidekicks_provider::process_registry::ProviderProcessRegistry;
use sidekicks_provider::run::posture::{ExecutionPostureService, compose_execution_posture};
use sidekicks_provider::runtime_binding::store::{CreateRuntimeBindingInput, RuntimeBindingStore};
use sidekicks_provider::runtime_binding::test_store::{
    binding_input, open_store, spawn_config_on, spawned_build, test_provider_account_id,
};
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;
use sidekicks_provider::spawn_environment::ReservedEnvironmentNames;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::writer::test_file::TestDatabase;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::task::TaskTracker;

use crate::DESCRIPTOR;
use crate::commands::CodexProviderCommandCache;
use crate::delivery::frames::{
    CodexFrameDelivery, CodexFrameDeliveryDependencies, CodexFrameEffects,
};
use crate::delivery::rows::CodexRowRun;
use crate::hooks::tools::CodexHookTools;
use crate::lifecycle::account_move::CodexBindingMove;
use crate::lifecycle::intake::observe_codex_session_frame;
use crate::lifecycle::intake::routed_frames::{CodexRoutedFramesIntake, apply_codex_routed_frames};
use crate::notification_routing::{CodexRoutedFrames, CodexSessionRouting};
use crate::permission_level::{CodexProfileFolders, compose_codex_profile_name};
use crate::pricing::compose_codex_live_pricing;
use crate::rate_limits::CodexRateLimitFiling;
use crate::run::control::{CodexRunControl, CodexRunControlDependencies};
use crate::run::faster_model_retry::{CodexFasterModelRetries, CodexFasterModelRetryDependencies};
use crate::run::routes::CodexRunRoutes;
use crate::run::self_started_turns::{
    CodexSelfStartedTurnDependencies, open_codex_self_started_turn,
};
use crate::run::start::record::{
    CodexBindingAdoptions, CodexRunCallDependencies, CodexSessionDisposal,
};
use crate::run::start::{CodexRunStart, CodexRunStartDependencies};
use crate::run::stopped_helpers::CodexStoppedHelpers;
use crate::run::turn_end_waiters::{CodexRecordExit, CodexTurnEndWaiters};
use crate::server_requests::{CodexAskKind, CodexInboundServerRequest, CodexServerRequestDecision};
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::test_service::{
    ScriptedCodexService, start_scripted_codex_service,
};
use crate::session::calls::{
    CodexSessionCallDependencies, CodexSessionTask, run_codex_session_call,
};
use crate::session::context_reading::{CodexContextStart, CodexSessionContextReadings};
use crate::session::establishment::answer_steer::{
    CodexAnswerSteerDependencies, CodexAnswerSteers,
};
use crate::session::establishment::{
    CodexSessionEstablishment, CodexSessionEstablishmentDependencies,
};
use crate::session::fork::CodexForkDependencies;
use crate::session::fork::config_change::CodexConfigForks;
use crate::session::inbound::{
    CodexAccountMove, CodexSessionCall, CodexSessionInbound, CodexSessionInboundHandler,
    CodexSessionInboundSender, codex_session_inbound, drain_codex_session_inbound,
};
use crate::session::lifecycle_call::CodexLifecycleCall;
use crate::session::peer_delivery::CodexPeerMessages;
use crate::session::recovery::{CodexServiceRecovery, CodexServiceRecoveryDependencies};
use crate::session::slots::CodexSessionSlots;
use crate::session::state::{CodexEstablishedConversation, CodexSessionRecord};
use crate::telemetry::exported_response::CodexExportedResponse;
use crate::thread::settings::CodexThreadSettings;
use crate::thread::view::CodexThreadPaths;
use crate::transport::connection::CodexForgottenRequest;
use crate::transport::connection::scripted_service::ScriptedService;

mod daemon_turns;
pub(crate) mod one_folder;
pub(crate) mod relaunches;
pub(crate) mod status_sink;

pub(crate) use self::daemon_turns::TestDaemonTurnBindings;

/// The conversation a test session starts on.
pub(crate) const TEST_THREAD: &str = "thread-1";

/// A session on a scripted service, the parts its task holds and the database under them.
pub(crate) struct TestCodexSession {
    /// The service and its script.
    pub(crate) scripted: ScriptedCodexService,
    /// What the session's task holds.
    pub(crate) task: TestCodexTask,
    /// The binding store on the database.
    pub(crate) bindings: Arc<RuntimeBindingStore>,
    /// The run engine and its dispatch, which record each call the session makes.
    pub(crate) engine: Arc<RecordingRunEngine>,
    /// The session's slot, holding its queue live.
    pub(crate) slots: Arc<CodexSessionSlots>,
    /// The run start on the session.
    pub(crate) run_start: Arc<CodexRunStart>,
    /// The binding each turn the daemon starts opens on.
    pub(crate) daemon_turn_bindings: Arc<TestDaemonTurnBindings>,
    /// The database.
    pub(crate) database: TestDatabase,
    /// Which provider process runs each session, as the test's establishments record it.
    pub(crate) processes: Arc<ProviderProcessRegistry>,
    /// What the session's intake told the run queue.
    pub(crate) queue: Arc<RecordedQueue>,
}

/// What the session's task holds: the record, its band and waits, its queue's items as they come,
/// and what its calls act through.
pub(crate) struct TestCodexTask {
    /// The record.
    pub(crate) record: CodexSessionRecord,
    /// Its routing band.
    pub(crate) routing: CodexSessionRouting,
    /// The waits on its turns.
    pub(crate) waiters: CodexTurnEndWaiters,
    /// What its calls act through.
    pub(crate) calls: CodexSessionCallDependencies,
    /// The run routes its deliveries read.
    pub(crate) run_routes: Arc<CodexRunRoutes>,
    /// What the open of a turn Codex started acts through.
    pub(crate) self_started: CodexSelfStartedTurnDependencies,
    /// The driver's ports the session's intake tells, the queue's intake among them.
    pub(crate) ports: Arc<DriverPorts>,
    /// The run engine an ended turn's end is recorded in.
    pub(crate) engine: Arc<dyn RunHost>,
    /// Run control on the session, which an ended turn's pause or continue is acted on through.
    pub(crate) run_control: Arc<CodexRunControl>,
    /// How each let-go the driver asked of the record said it stopped being its session's.
    pub(crate) let_go_exits: Vec<CodexRecordExit>,
    /// The live pricing over `ports` that its reroutes mark and its copies price through.
    pub(crate) pricing: Arc<LivePricing>,
    /// The daemon's own messages the session was handed, which its intake settles.
    pub(crate) peer_messages: Arc<CodexPeerMessages>,
    items: mpsc::UnboundedReceiver<CodexSessionInbound>,
    context_readings: CodexSessionContextReadings,
}

/// A disposal the tests read none of.
struct NoDisposal;

/// Binds no file: the tests' messages carry none.
struct NoAttachments;

/// Hands each item of the session's queue to the test.
struct ItemsToTest {
    items: mpsc::UnboundedSender<CodexSessionInbound>,
}

/// Frame effects the tests read none of.
struct NoEffects;

impl TestCodexSession {
    /// A session on conversation [`TEST_THREAD`] at Ask, registered on its service, with no
    /// binding.
    pub(crate) async fn start() -> Self {
        Self::start_on(start_scripted_codex_service()).await
    }

    /// A session as [`Self::start`] makes it, on `scripted`'s service.
    pub(crate) async fn start_on(scripted: ScriptedCodexService) -> Self {
        let database = TestDatabase::new(schema_parts());
        let engine = Arc::new(RecordingRunEngine::default());
        let bindings = Arc::new(open_store(&database).await);
        let run_routes = Arc::new(CodexRunRoutes::default());
        let pending_compactions = PendingCompactionRegistry::default();
        let ports = Arc::new(DriverPorts::new());
        let pricing = compose_codex_live_pricing(&ports);
        let delivery = Arc::new(CodexFrameDelivery::new(CodexFrameDeliveryDependencies {
            engine: Arc::clone(&engine) as _,
            dispatch: Arc::clone(&engine) as _,
            run_routes: Arc::clone(&run_routes),
            reviewer_denials: Arc::new(PortRegistration::new("reviewer denial")),
            command_output: Arc::new(PortRegistration::new("command output")),
            pending_compactions: pending_compactions.clone(),
            stopped_helpers: Arc::new(CodexStoppedHelpers::new(TaskTracker::new())),
            effects: Arc::new(NoEffects),
            provider_accounts: Arc::new(PortRegistration::new("provider accounts")),
            pricing: Arc::clone(&pricing),
            tool_traces: Arc::new(PortRegistration::new("tool traces")),
            file_tool_writes: Arc::clone(&ports.file_tool_writes),
            line_shells: Arc::from(Vec::new()),
        }));
        let session_id = new_session_id();
        let lead_agent_id = new_agent_id();
        let (inbound, items) = test_session_queue(session_id);
        let slots = Arc::new(CodexSessionSlots::new());
        slots
            .claim_establishing(session_id)
            .await
            .expect("the session's slot is free")
            .install(inbound.clone());
        let (record, routing) =
            open_test_record(&scripted, session_id, lead_agent_id, inbound, &delivery).await;
        let config_forks = Arc::new(CodexConfigForks::new(
            Arc::clone(&slots),
            TaskTracker::new(),
        ));
        let calls = CodexSessionCallDependencies {
            forks: CodexForkDependencies {
                delivery,
                release: Arc::clone(&scripted.dependencies.release),
                bindings: Arc::clone(&bindings) as Arc<dyn RuntimeBindingWriter>,
                services: CodexServiceRegistry::holding(&scripted),
                tool_server_route: Arc::new(PortRegistration::new("tool server route")),
                callback_tool_host: Arc::new(PortRegistration::new("callback tool host")),
                hook_tools: Arc::new(CodexHookTools::new(Vec::new())),
                reviewer_denials: Arc::new(PortRegistration::new("reviewer denial")),
                pending_compactions,
                session_relaunched: Arc::new(PortRegistration::new("session relaunched")),
            },
            runs: CodexRunCallDependencies {
                run_routes: Arc::clone(&run_routes),
                config_forks: Arc::clone(&config_forks),
                adoptions: Arc::new(CodexBindingAdoptions::default()),
                bindings: Arc::clone(&bindings) as Arc<dyn RuntimeBindingWriter>,
                disposal: Arc::new(NoDisposal),
            },
        };
        let daemon_turn_bindings = Arc::new(TestDaemonTurnBindings::new(lead_agent_id));
        let run_start = Arc::new(CodexRunStart::new(CodexRunStartDependencies {
            slots: Arc::clone(&slots),
            config_forks,
            run_routes: Arc::clone(&run_routes),
            engine: Arc::clone(&engine) as _,
            attachments: Arc::new(NoAttachments),
            dispatch: Arc::clone(&engine) as _,
        }));
        let self_started = CodexSelfStartedTurnDependencies {
            engine: Arc::clone(&engine) as _,
            daemon_turn_bindings: Arc::clone(&daemon_turn_bindings)
                as Arc<dyn DaemonTurnBindingResolver>,
            delivery: Arc::clone(&calls.forks.delivery),
        };
        let queue = Arc::new(RecordedQueue::default());
        assert!(ports.message_taken.register(queue.clone()).is_ok());
        assert!(ports.message_refused.register(queue.clone()).is_ok());
        assert!(ports.message_given_back.register(queue.clone()).is_ok());
        assert!(ports.continue_given_back.register(queue.clone()).is_ok());
        let retries = Arc::new(CodexFasterModelRetries::new(
            CodexFasterModelRetryDependencies {
                slots: Arc::clone(&slots),
                run_routes: Arc::clone(&run_routes),
                run_start: Arc::clone(&run_start),
                dispatch: Arc::clone(&engine) as _,
            },
        ));
        let run_control = Arc::new(CodexRunControl::new(CodexRunControlDependencies {
            slots: Arc::clone(&slots),
            config_forks: Arc::clone(&calls.runs.config_forks),
            run_routes: Arc::clone(&run_routes),
            run_start: Arc::clone(&run_start),
            retries,
            attachments: Arc::new(NoAttachments),
            dispatch: Arc::clone(&engine) as _,
            run_pauses: Arc::clone(&ports.run_pauses),
            continued_messages: Arc::clone(&ports.continued_messages),
            tasks: TaskTracker::new(),
        }));
        let context_readings =
            CodexSessionContextReadings::new(session_id, CodexContextStart::FirstRequest);
        Self {
            scripted,
            task: TestCodexTask {
                record,
                routing,
                waiters: CodexTurnEndWaiters::default(),
                calls,
                run_routes,
                self_started,
                ports,
                engine: Arc::clone(&engine) as _,
                run_control,
                let_go_exits: Vec::new(),
                pricing,
                peer_messages: Arc::default(),
                items,
                context_readings,
            },
            bindings,
            engine,
            slots,
            run_start,
            daemon_turn_bindings,
            database,
            processes: Arc::new(ProviderProcessRegistry::default()),
            queue,
        }
    }

    /// The payload of every session-wide event the session's frames appended, in order.
    pub(crate) fn session_event_payloads(&self) -> Vec<Value> {
        self.engine
            .deliveries()
            .into_iter()
            .filter(|delivery| delivery.kind == "sessionEvent")
            .filter_map(|delivery| delivery.payload)
            .collect()
    }

    /// Records a binding of Codex on conversation `conversation-1` and answers its id.
    pub(crate) async fn record_binding(&self) -> RuntimeBindingId {
        self.bindings
            .create(CreateRuntimeBindingInput {
                provider_name: DESCRIPTOR.provider_id(),
                ..binding_input(
                    spawn_config_on(test_provider_account_id()),
                    spawned_build("0.130.0", "/opt/codex/bin"),
                )
            })
            .await
            .expect("the binding is recorded")
            .id
    }

    /// The answers' steers over the session's routes, run start, engine and queue stand-in.
    pub(crate) fn answer_steers(&self) -> Arc<CodexAnswerSteers> {
        Arc::new(CodexAnswerSteers::new(CodexAnswerSteerDependencies {
            run_routes: Arc::clone(&self.task.run_routes),
            run_start: Arc::clone(&self.run_start),
            dispatch: Arc::clone(&self.engine) as _,
            continue_given_back: Arc::clone(&self.task.ports.continue_given_back),
            tasks: TaskTracker::new(),
        }))
    }
}

impl TestCodexSession {
    /// An establishment on the session's service and delivery, every conversation it composes
    /// running in `folder`'s `work` on the test's account, its command channels under `folder`.
    pub(crate) fn establishment(&self, folder: &Path) -> CodexSessionEstablishment {
        self.establishment_on(folder, CodexServiceRegistry::holding(&self.scripted))
    }

    /// An establishment as [`Self::establishment`] makes it, its services `services`'.
    pub(crate) fn establishment_on(
        &self,
        folder: &Path,
        services: Arc<CodexServiceRegistry>,
    ) -> CodexSessionEstablishment {
        let spawn_contexts = one_folder::one_folder_spawn_contexts(folder.join("work"));
        let provider_commands = CodexProviderCommandCache::new(
            Arc::new(PortRegistration::new("server prompts")),
            Arc::new(|_session_id| None),
            Arc::clone(&services),
            Arc::clone(&spawn_contexts),
            Arc::new(PortRegistration::new("provider accounts")),
        );
        CodexSessionEstablishment::new(CodexSessionEstablishmentDependencies {
            services,
            spawn_contexts,
            execution_postures: Arc::new(ExecutionPostureService::new(
                folder,
                folder.join("session-token"),
            )),
            base_environment: Arc::from([]),
            reserved_names: Arc::new(ReservedEnvironmentNames::of_providers(&[&DESCRIPTOR])),
            helper_roles_folder: folder.join("roles"),
            tool_server_route: Arc::new(PortRegistration::new("tool server route")),
            callback_tool_host: Arc::new(PortRegistration::new("callback tool host")),
            hook_tools: Arc::new(CodexHookTools::new(Vec::new())),
            delivery: Arc::clone(&self.task.calls.forks.delivery),
            run_routes: Arc::clone(&self.task.run_routes),
            provider_commands,
            processes: Arc::clone(&self.processes),
            reviewer_denials: Arc::new(PortRegistration::new("reviewer denial")),
            command_channel_root: folder.join("command-channels"),
        })
    }

    /// A recovery over the session's slots, service, engine and [`Self::establishment`] in
    /// `folder`, telling `reviewer_denials`, `process_gone` and `session_relaunched`.
    pub(crate) fn recovery(
        &self,
        folder: &Path,
        reviewer_denials: Arc<PortRegistration<Arc<dyn ReviewerDenialPort>>>,
        process_gone: Arc<PortRegistration<Arc<dyn ProcessGoneListener>>>,
        session_relaunched: Arc<PortRegistration<Arc<dyn SessionRelaunchListener>>>,
    ) -> Arc<CodexServiceRecovery> {
        Arc::new(CodexServiceRecovery::new(
            CodexServiceRecoveryDependencies {
                slots: Arc::clone(&self.slots),
                establishment: Arc::new(self.establishment(folder)),
                services: CodexServiceRegistry::holding(&self.scripted),
                release: Arc::clone(&self.scripted.dependencies.release),
                run_ends: Arc::clone(&self.engine) as _,
                dispatch: Arc::clone(&self.engine) as _,
                answer_steers: self.answer_steers(),
                reviewer_denials,
                process_gone,
                session_relaunched,
                rate_limits: CodexRateLimitFiling::new(Arc::new(PortRegistration::new("usage"))),
                tasks: TaskTracker::new(),
            },
        ))
    }
}

impl TestCodexTask {
    /// What the session's task holds, beside what its calls act through.
    pub(crate) fn split(&mut self) -> (CodexSessionTask<'_>, &CodexSessionCallDependencies) {
        (
            CodexSessionTask {
                record: &mut self.record,
                routing: &mut self.routing,
                waiters: &mut self.waiters,
                context_readings: &self.context_readings,
            },
            &self.calls,
        )
    }

    /// The next item of the session's queue.
    pub(crate) async fn next_item(&mut self) -> CodexSessionInbound {
        self.items
            .recv()
            .await
            .expect("the session's queue is open")
    }

    /// Handles the next item of the session's queue as the session's task does.
    pub(crate) async fn handle_next(&mut self) {
        let item = self.next_item().await;
        self.handle(item).await;
    }

    /// Handles `item` on the record: a frame observed, routed and delivered, a call run on it, and
    /// what each delivered applied through the session's intake; the waits settled after each.
    /// Unlike the session's task it keeps no side question's frames apart, records no settled
    /// output speed, acts on no step's end (so no pause is taken), refreshes no skills, delivers no
    /// streamed text when it falls due, prices no exported response and shows no view.
    pub(crate) async fn handle(&mut self, item: CodexSessionInbound) {
        match item {
            CodexSessionInbound::Frame { method, params } => {
                open_codex_self_started_turn(
                    &mut CodexSessionTask {
                        record: &mut self.record,
                        routing: &mut self.routing,
                        waiters: &mut self.waiters,
                        context_readings: &self.context_readings,
                    },
                    &self.calls.runs,
                    &self.self_started,
                    &method,
                    &params,
                )
                .await;
                observe_codex_session_frame(&mut self.record, &method, &params);
                let delivery = Arc::clone(&self.calls.forks.delivery);
                let routed = self
                    .routing
                    .route_notification(&delivery, &mut self.record, method, params)
                    .await;
                self.apply(routed).await;
            }
            CodexSessionInbound::Call(call) => {
                let routed = Box::pin(run_codex_session_call(
                    call,
                    &mut CodexSessionTask {
                        record: &mut self.record,
                        routing: &mut self.routing,
                        waiters: &mut self.waiters,
                        context_readings: &self.context_readings,
                    },
                    &self.calls,
                ))
                .await;
                self.apply(routed).await;
            }
            CodexSessionInbound::HeldThread { .. }
            | CodexSessionInbound::SideQuestionReleased { .. }
            | CodexSessionInbound::ExportedResponses(..) => {}
            // The test's task meters no spend, so the bindings move at once.
            CodexSessionInbound::AccountMoved(account_move) => {
                let record = &mut self.record;
                CodexBindingMove::plan(
                    record.session_id,
                    Some((&mut record.provider_account_id, record.binding_id.as_ref())),
                    account_move,
                )
                .land(
                    &*self.calls.runs.bindings,
                    &self.ports.session_account_moves,
                )
                .await;
            }
            // A let-go is kept and answered; the record stays for the test to read.
            CodexSessionInbound::Lifecycle(CodexLifecycleCall::LetGo { exit, reply }) => {
                self.let_go_exits.push(exit);
                let _unheard = reply.send(());
            }
            CodexSessionInbound::Ask { .. }
            | CodexSessionInbound::AsksWithdrawn { .. }
            | CodexSessionInbound::Lifecycle(_) => {
                panic!(
                    "the test's service asks nothing and its driver calls nothing else of its own"
                )
            }
        }
        self.waiters.settle(&self.record);
    }

    /// Runs `flow` while handling each item of the session's queue as the session's task does,
    /// in arrival order, and answers `flow`'s output.
    pub(crate) async fn drive<Output>(&mut self, flow: impl Future<Output = Output>) -> Output {
        let mut flow = std::pin::pin!(flow);
        loop {
            tokio::select! {
                biased;
                output = &mut flow => return output,
                item = self.items.recv() => {
                    self.handle(item.expect("the session's queue is open")).await;
                }
            }
        }
    }

    // What a frame's delivery reported, applied as the session's intake applies it.
    async fn apply(&mut self, routed: CodexRoutedFrames) {
        apply_codex_routed_frames(
            &CodexRoutedFramesIntake {
                ports: &self.ports,
                engine: &self.engine,
                run_routes: &self.run_routes,
                run_control: &self.run_control,
                config_forks: &self.calls.runs.config_forks,
                delivery: &self.calls.forks.delivery,
                peer_messages: &self.peer_messages,
            },
            &mut self.record,
            routed,
        )
        .await;
    }
}

/// The queue of `session_id`, with each item it takes handed to the test as it comes.
pub(crate) fn test_session_queue(
    session_id: SessionId,
) -> (
    CodexSessionInboundSender,
    mpsc::UnboundedReceiver<CodexSessionInbound>,
) {
    let (inbound, receiver) = codex_session_inbound(session_id);
    let (items_sender, items) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        drain_codex_session_inbound(
            receiver,
            &mut ItemsToTest {
                items: items_sender,
            },
        )
        .await;
    });
    (inbound, items)
}

/// The record of `session_id`'s conversation [`TEST_THREAD`] at Ask on `scripted`'s service, led
/// by `lead_agent_id`, its queue `inbound` attached there and its frames routed through `delivery`,
/// and its routing band.
pub(crate) async fn open_test_record(
    scripted: &ScriptedCodexService,
    session_id: SessionId,
    lead_agent_id: AgentId,
    inbound: CodexSessionInboundSender,
    delivery: &Arc<CodexFrameDelivery>,
) -> (CodexSessionRecord, CodexSessionRouting) {
    scripted.service.attach_session(inbound.clone());
    scripted
        .service
        .register_thread(TEST_THREAD.to_owned(), session_id);
    let mut routing = CodexSessionRouting::new();
    let mut record = CodexSessionRecord::new(CodexEstablishedConversation {
        session_id,
        lead_agent_id,
        service: Arc::clone(&scripted.service),
        inbound,
        thread_id: TEST_THREAD.to_owned(),
        binding_id: None,
        provider_account_id: test_provider_account_id(),
        turn_boundaries: Vec::new(),
        thread_settings: test_thread_settings(),
        execution_posture: test_record_posture(),
        session_mode: SessionMode::Build,
        output_speed_request: None,
        declared_output_speed: None,
        reasoning_effort: None,
        thread_paths: CodexThreadPaths::default(),
        on_mcp_server_status: None,
        daemon_tool_servers: None,
    });
    routing
        .bind_session_thread(
            delivery,
            &mut record,
            TEST_THREAD.to_owned(),
            sidekicks_provider::usage_delta_accountant::ThreadBaseEstablishment::Fresh,
        )
        .await;
    (record, routing)
}

/// The shared services [`test_driver_services`] gives, with Codex's own reserved names and
/// background work in place of the stand-in providers'. Called on a tokio runtime.
pub(crate) fn codex_test_driver_services() -> DriverServices {
    DriverServices {
        reserved_names: Arc::new(ReservedEnvironmentNames::of_providers(&[&DESCRIPTOR])),
        background_work: Arc::new(BackgroundWorkForms::of_providers(&[&DESCRIPTOR])),
        ..test_driver_services()
    }
}

/// The settings of a test session's conversation at Ask.
pub(crate) fn test_thread_settings() -> CodexThreadSettings {
    CodexThreadSettings {
        working_directory: PathBuf::from("/work/repository"),
        model: "gpt-5".to_owned(),
        model_context_window: None,
        effort: None,
        level: PermissionLevel::Ask,
        profile_folders: CodexProfileFolders {
            working_directory: PathBuf::from("/work/repository"),
            git_common_folder: None,
            deny_paths: Vec::new(),
            personal_denies: Vec::new(),
            command_channel_folder: PathBuf::from("/data/command-channels/session"),
        },
        command_environment: Vec::new(),
        subagent_policy: None,
        helper_roles: Vec::new(),
        tool_servers: Vec::new(),
        base_instructions: None,
        auto_memory: None,
    }
}

/// A `thread/fork` reply naming `thread_id` under the profile `settings` asks for.
pub(crate) fn fork_reply(thread_id: &str, settings: &CodexThreadSettings) -> Value {
    json!({
        "thread": {"id": thread_id, "sessionId": "codex-session"},
        "activePermissionProfile": {
            "id": compose_codex_profile_name(settings.level, &settings.profile_folders),
        },
    })
}

/// A create of `session_id` on `gpt-5` at Ask over the whole disk, in Build, on the person's own
/// sign-in.
pub(crate) fn create_session_params(session_id: SessionId) -> CreateSessionParams {
    CreateSessionParams {
        session_id,
        agent_id: new_agent_id(),
        config: Map::new(),
        model: ProviderToken::new("gpt-5".to_owned()).expect("the model fits"),
        effort: None,
        larger_window: None,
        execution_posture: Some(compose_execution_posture(
            PermissionLevel::Ask,
            FilesystemPath::new("/".to_owned()).expect("the root is a path"),
        )),
        mode: SessionMode::Build,
        output_speed: None,
        options: Vec::new(),
        row_values: Record::default(),
        callback_tools: None,
        subagent_policy: None,
        auto_compact_percent: None,
        tool_servers: None,
        output_schema: None,
        provider_account_id: test_provider_account_id(),
        account_pin: SessionAccountPin::Pinned,
        on_mcp_server_status: None,
    }
}

/// Answers, as the service, the two `config/read`s a start, resume or fork sends first, of its
/// folder and of no folder, each with an empty config.
pub(crate) async fn answer_loaded_servers_reads(script: &mut ScriptedService) {
    answer_config_reads(script, 2).await;
}

/// Answers, as the service, the two `config/read`s of the person's Codex settings a start or
/// resume sends before its servers' reads, on the account's home and on the person's own folder,
/// each with an empty config.
pub(crate) async fn answer_personal_denies_reads(script: &mut ScriptedService) {
    answer_config_reads(script, 2).await;
}

// Answers the next `count` sent messages, each a `config/read`, with an empty config and layers.
async fn answer_config_reads(script: &mut ScriptedService, count: usize) {
    for _ in 0..count {
        let read = script.next_sent().await;
        assert_eq!(read["method"], "config/read");
        script.answer(&read, &json!({"config": {}, "origins": {}, "layers": []}));
    }
}

/// Answers, as the service, a fork of [`TEST_THREAD`] onto `fork_thread_id` under `settings`
/// and the let-go of the conversation left, answering the fork's model to the caller.
pub(crate) async fn answer_fork(
    script: &mut ScriptedService,
    fork_thread_id: &str,
    settings: &CodexThreadSettings,
) -> Value {
    answer_loaded_servers_reads(script).await;
    let forked = script.next_sent().await;
    assert_eq!(forked["method"], "thread/fork");
    assert_eq!(forked["params"]["threadId"], TEST_THREAD);
    script.answer(&forked, &fork_reply(fork_thread_id, settings));
    let mode = script.next_sent().await;
    assert_eq!(mode["method"], "thread/settings/update");
    script.answer(&mode, &json!({}));
    let turns = script.next_sent().await;
    assert_eq!(turns["method"], "thread/turns/list");
    script.answer(&turns, &no_turns());
    let listed = script.next_sent().await;
    assert_eq!(listed["method"], "thread/backgroundTerminals/list");
    script.answer(&listed, &json!({"data": []}));
    let unsubscribed = script.next_sent().await;
    assert_eq!(unsubscribed["method"], "thread/unsubscribe");
    assert_eq!(unsubscribed["params"]["threadId"], TEST_THREAD);
    script.answer(&unsubscribed, &json!({"status": "unsubscribed"}));
    forked["params"]["model"].clone()
}

/// A `thread/turns/list` page with no turns on it.
pub(crate) fn no_turns() -> Value {
    json!({"data": [], "nextCursor": null})
}

/// A `turn/started` of `turn_id` on [`TEST_THREAD`], as the service sends it.
pub(crate) fn turn_started(turn_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "turn/started",
        "params": {
            "threadId": TEST_THREAD,
            "turn": {"id": turn_id, "items": [], "status": "inProgress"},
        },
    })
}

/// A `turn/completed` of `turn_id` on `thread_id` ending `status`, as the service sends it.
pub(crate) fn turn_completed(thread_id: &str, turn_id: &str, status: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "turn/completed",
        "params": {
            "threadId": thread_id,
            "turn": {"id": turn_id, "items": [], "status": status},
        },
    })
}

/// A `turn/start` reply naming `turn_id`.
pub(crate) fn turn_reply(turn_id: &str) -> Value {
    json!({"turn": {"id": turn_id, "items": [], "status": "inProgress"}})
}

impl CodexSessionDisposal for NoDisposal {
    fn dispose(&self, _session_id: SessionId) {}
}

impl AttachmentResolver for NoAttachments {
    fn resolve_attachments(
        &self,
        _session_id: SessionId,
        _artifact_ids: Vec<ArtifactId>,
    ) -> BoxFuture<'_, Result<Vec<ProviderAttachment>, Box<dyn std::error::Error + Send + Sync>>>
    {
        async { Ok(Vec::new()) }.boxed()
    }
}

impl ItemsToTest {
    fn hand(&self, item: CodexSessionInbound) {
        // A test that ended reads no more.
        let _unread = self.items.send(item);
    }
}

impl CodexSessionInboundHandler for ItemsToTest {
    fn frame(&mut self, method: String, params: Box<RawValue>) -> BoxFuture<'_, ()> {
        self.hand(CodexSessionInbound::Frame { method, params });
        async {}.boxed()
    }

    fn ask(
        &mut self,
        request: CodexInboundServerRequest,
        decision: oneshot::Sender<Result<CodexServerRequestDecision, DriverError>>,
    ) -> BoxFuture<'_, ()> {
        self.hand(CodexSessionInbound::Ask { request, decision });
        async {}.boxed()
    }

    fn asks_withdrawn(&mut self, dropped: Vec<CodexForgottenRequest>) -> BoxFuture<'_, ()> {
        self.hand(CodexSessionInbound::AsksWithdrawn { dropped });
        async {}.boxed()
    }

    fn held_thread(&mut self, thread_id: String, is_held: bool) {
        self.hand(CodexSessionInbound::HeldThread { thread_id, is_held });
    }

    fn side_question_released(&mut self, thread_id: String) {
        self.hand(CodexSessionInbound::SideQuestionReleased { thread_id });
    }

    fn call(&mut self, call: CodexSessionCall) -> BoxFuture<'_, ()> {
        self.hand(CodexSessionInbound::Call(call));
        async {}.boxed()
    }

    fn lifecycle(&mut self, call: CodexLifecycleCall) -> BoxFuture<'_, ()> {
        self.hand(CodexSessionInbound::Lifecycle(call));
        async {}.boxed()
    }

    fn account_moved(&mut self, account_move: CodexAccountMove) -> BoxFuture<'_, ()> {
        self.hand(CodexSessionInbound::AccountMoved(account_move));
        async {}.boxed()
    }

    fn exported_responses(&mut self, responses: Vec<CodexExportedResponse>) -> BoxFuture<'_, ()> {
        self.hand(CodexSessionInbound::ExportedResponses(responses));
        async {}.boxed()
    }

    fn next_deadline(&self) -> Option<Instant> {
        None
    }

    fn deadline_reached(&mut self, _now: Instant) -> BoxFuture<'_, ()> {
        async {}.boxed()
    }
}

impl CodexFrameEffects for NoEffects {
    fn withdraw_ask(
        &self,
        _session_id: SessionId,
        _provider_account_id: &ProviderAccountId,
        _request_id: &str,
        _ask_kind: CodexAskKind,
    ) {
    }

    fn forget_turn_asks(&self, _session_id: SessionId, _turn_id: &str) {}

    fn on_tool_boundary(&self, _boundary: RunToolBoundary) {}

    fn on_turn_paused(&self, _session_id: SessionId) {}

    fn plan_proposed(&self, _run: &CodexRowRun, _text: &str, _turn_id: &str, _item_id: &str) {}

    fn question_asked(&self, _question: ProviderQuestion) {}
}

/// The posture a test session's record runs at: read-only over the whole disk.
fn test_record_posture() -> ExecutionPosture {
    compose_execution_posture(
        PermissionLevel::Readonly,
        FilesystemPath::new("/".to_owned()).expect("the root is a path"),
    )
}
