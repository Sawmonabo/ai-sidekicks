//! Test support for the Claude driver: a scripted Claude Code process that records everything the
//! driver writes to it and answers each control request as scripted, approval ports that record
//! what reaches them, and one live session on the driver's own composition, reached through its
//! routing, queue, session task, stream, requests and interventions.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures::FutureExt;
use serde_json::Value;
use sidekicks_contracts::command::ExitCode;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::control::{ProcessExit, ProcessExitWithCode};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::background_work::BackgroundWorkForms;
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::session_control::CreateSessionParams;
use sidekicks_provider::driver::test_registry::{
    new_agent_id, new_run_id, new_session_id, test_driver_services,
};
use sidekicks_provider::driver::{DriverServices, ProviderAccountFolders};
use sidekicks_provider::port::run_host::test_host::RecordingRunEngine;
use sidekicks_provider::port::tool_server_route::ToolServerConversation;
use sidekicks_provider::pricing::store::HeldPriceList;
use sidekicks_provider::pricing::test_fixture::{ListServer, started_list};
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_provider::run::posture::compose_execution_posture;
use sidekicks_provider::runtime_binding::test_store::{spawned_build, test_provider_account_id};
use sidekicks_provider::spawn_environment::ReservedEnvironmentNames;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_std::scheduler::test_wall_clock::TestWallClock;
use sidekicks_store::database::writer::test_file::TestDatabase;
use sidekicks_workspace::git::process::test_git_runner;
use sidekicks_workspace::git::worktree::staged_changes::StagedChangesWorktrees;
use tempfile::TempDir;
use tokio::sync::{Notify, SetOnce};
use tokio_util::sync::CancellationToken;

use self::channel::ScriptedChannel;
use self::daemon_services::{
    RecordingPorts, RecordingUsage, ScriptedAttachments, test_callback_tool_binding,
};
use self::driver::{RecordedRelaunches, ScriptedDriver, create_params};
use self::starts::{SCRIPTED_BUILD_VERSION, ScriptedStartRecord, ScriptedStarts};
use crate::DESCRIPTOR;
use crate::delivery::requests::ClaudeInboundRequests;
use crate::delivery::stream::ClaudeSessionStream;
use crate::intervention::ClaudeInterventions;
use crate::lifecycle::{ClaudeDriver, ClaudeSessionParts};
use crate::mcp::loads::ClaudeMcpRestrictions;
use crate::run::routes::{ClaudeChildRunRoute, ClaudeRunRoutes, ClaudeTurnOpener};
use crate::run::start::ClaudeRunStart;
use crate::session::added_folders::ClaudeAddedFolderReports;
use crate::session::answered_commands::{ClaudeAttachedAdvisor, unreadable_claude_command_choices};
use crate::session::frame_observation::ClaudeStreamFrameRead;
use crate::session::permission_level::claude_permission_mode_for;
use crate::session::permission_mode::ClaudePermissionModeRecord;
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::process::{ClaudeProcessListener, ClaudeStreamFrame, release_ended_turn};
use crate::session::state::{
    ClaudeLiveSettings, ClaudeRequestedSpawn, ClaudeSpawnBinding, LiveClaudeSession,
};
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::declarations::{ClaudeInitializeDeclaration, ClaudeOfferedModel};
use crate::session::transport::inbound::{ClaudeControlFrameReader, ClaudeInboundRequestEvent};
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::spawn::settings::ClaudeSessionAdvisor;
use crate::spawn::settings::launch_held::ClaudeLaunchHeld;

pub(crate) mod channel;
pub(crate) mod daemon_services;
pub(crate) mod driver;
pub(crate) mod held_calls;
pub(crate) mod starts;

/// The current process's conversation in reusable frame fixtures.
pub(crate) const SCRIPTED_PROVIDER_SESSION_ID: &str = "provider-session";

/// One live session on a scripted process, opened through the driver's own create over a
/// recording run engine: frames and requests go through the process listener, the session's queue
/// and its task, as the reader hands them over. Built inside a Tokio runtime, since the session's
/// task is spawned.
pub(crate) struct ScriptedSession {
    /// The driver the session was opened on.
    pub(crate) driver: Arc<ClaudeDriver>,
    /// The person's home the driver reads the person's own config in.
    pub(crate) home: PathBuf,
    /// The session.
    pub(crate) session_id: SessionId,
    /// Its process.
    pub(crate) channel: Arc<ScriptedChannel>,
    /// The run engine.
    pub(crate) engine: Arc<RecordingRunEngine>,
    /// The approval ports and the queue's intake of taken messages.
    pub(crate) ports: Arc<RecordingPorts>,
    /// The staged files.
    pub(crate) attachments: Arc<ScriptedAttachments>,
    /// The usage record.
    pub(crate) usage: Arc<RecordingUsage>,
    /// The live session.
    pub(crate) live: Arc<LiveClaudeSession>,
    /// Its stream.
    pub(crate) stream: Arc<ClaudeSessionStream>,
    /// The driver's session pieces.
    pub(crate) parts: Arc<ClaudeSessionParts>,
    /// The run start.
    pub(crate) start: ClaudeRunStart,
    /// The requests.
    pub(crate) requests: Arc<ClaudeInboundRequests>,
    /// The interventions.
    pub(crate) interventions: Arc<ClaudeInterventions>,
    /// The wall clock the driver's scheduler runs on, which a test moves.
    pub(crate) wall_clock: Arc<TestWallClock>,
    /// Where a test registers the price list the driver's pricing reads.
    pub(crate) price_list: Arc<PortRegistration<Arc<HeldPriceList>>>,
    /// The daemon's data folder the driver runs over.
    pub(crate) data_folder: PathBuf,
    /// Every process start the driver makes after the session's own.
    pub(crate) starts: Arc<ScriptedStarts>,
    /// The relaunches the driver reported to the session directory.
    pub(crate) relaunches: Arc<RecordedRelaunches>,
    started: ScriptedStartRecord,
    control_frames: Mutex<ClaudeControlFrameReader>,
    // How many control requests the session's start wrote.
    start_requests: usize,
    // The home, working folder and database the session's start read from.
    _folder: TempDir,
    _database: TestDatabase,
}

/// A runtime binding id spelled from `name`.
pub(crate) fn binding_id(name: &str) -> RuntimeBindingId {
    RuntimeBindingId::new(name.to_owned()).expect("a test binding id fits")
}

/// The posture every scripted session runs at, Ask: its create's, its live session's and a daemon
/// turn's admission's.
pub(crate) fn scripted_posture() -> ExecutionPosture {
    compose_execution_posture(PermissionLevel::Ask, None)
}

/// The shared services [`test_driver_services`] gives, with Claude Code's own reserved names and
/// background work in place of the stand-in providers'. Called on a tokio runtime.
pub(crate) fn claude_test_driver_services() -> DriverServices {
    let services = test_driver_services();
    sidekicks_provider::driver::test_registry::register_test_pack(
        &services.ports.session_packs,
        sidekicks_provider::driver::session_pack::SkillPack::default(),
    );
    DriverServices {
        reserved_names: Arc::new(ReservedEnvironmentNames::of_providers(&[&DESCRIPTOR])),
        background_work: Arc::new(BackgroundWorkForms::of_providers(&[&DESCRIPTOR])),
        ..services
    }
}

/// A live session at Ask on the scripted process `channel`.
pub(crate) fn scripted_live_session(
    session_id: SessionId,
    channel: Arc<dyn ClaudeProcessChannel>,
) -> LiveClaudeSession {
    let execution_posture = scripted_posture();
    let choices = unreadable_claude_command_choices("unread");
    LiveClaudeSession {
        commands: Arc::default(),
        interrupt_hooks: crate::hooks::interrupt::ClaudeInterruptHooks::new(Arc::new(
            sidekicks_std::port_registration::PortRegistration::new("agent hooks"),
        )),
        titles: tokio::sync::Mutex::default(),
        session_id,
        tool_conversation: ToolServerConversation::of_session(session_id),
        agent_id: new_agent_id(),
        provider_session_id: SCRIPTED_PROVIDER_SESSION_ID.to_owned(),
        overlapped_terminal: AtomicBool::default(),
        channel,
        document_environment: BTreeMap::new(),
        spawn_binding: ClaudeSpawnBinding {
            output_schema_digest: None,
        },
        spawn_bound_legs: ClaudeSpawnBoundLegs {
            planning_transcript: None,
            project_id: None,
            project_notes: None,
            payer: crate::account::ClaudeSessionAccount::new(
                test_provider_account_id(),
                ProviderAccountFolders {
                    configuration_folder: PathBuf::from("/account"),
                    credential_store_folder: PathBuf::from("/account/store"),
                    identity: None,
                },
            ),
            guest: None,
            skill_pack: Arc::default(),
            agent: None,
            agent_settings: None,
            session_id,
            model: "opus".to_owned(),
            effort: None,
            execution_posture: Some(execution_posture.clone()),
            working_directory: PathBuf::from("/work"),
            git_common_folder: None,
            callback_tools: None,
            subagent_policy: None,
            auto_compact_percent: None,
            tool_servers: Vec::new(),
            output_schema: None,
            on_callback_tool_call: None,
            on_mcp_server_status: None,
            credential_deny_paths: Vec::new(),
            tools_folder: std::path::PathBuf::from("/private/tools"),
            memory_folders: Vec::new(),
            working_folders: vec![PathBuf::from("/work")],
            background_work: Arc::new(BackgroundWorkForms::of_providers(&[&DESCRIPTOR])),
            spawn_environment: Vec::new(),
            advisor: ClaudeSessionAdvisor::Unpicked,
            output_style: None,
            auto_memory: None,
            language: None,
            command_channel: None,
            can_ask_for_credentials: true,
            continues_interrupted_turn: false,
        },
        launch_held: ClaudeLaunchHeld::default(),
        initialize: ClaudeInitializeDeclaration::default(),
        command_choices: async move { choices }.boxed().shared(),
        account: ClaudeProcessAccount::new(Some(test_provider_account_id())),
        is_new_conversation: true,
        compaction_changes: tokio::sync::Mutex::new(()),
        settings: Mutex::new(ClaudeLiveSettings {
            compaction: crate::compaction::bound::ClaudeCompaction::default(),
            execution_posture: Some(execution_posture),
            session_mode: SessionMode::Build,
            advisor: ClaudeSessionAdvisor::Unpicked,
            output_style: None,
            running_model: "opus".to_owned(),
            attached_advisor: ClaudeAttachedAdvisor::Unreported,
            applied_output_speed: None,
            ultracode_requested: None,
            ultracode: None,
            effort: None,
            applied_effort: None,
            pending_settings: None,
        }),
        permission_mode: Arc::new(ClaudePermissionModeRecord::new(claude_permission_mode_for(
            Some(PermissionLevel::Ask),
        ))),
        spawned_version: spawned_build(SCRIPTED_BUILD_VERSION, "/scripted/claude"),
        resumed_binding_id: None,
        requested_spawn: ClaudeRequestedSpawn::default(),
        process_identity: ProviderProcessIdentity {
            process_id: 1,
            spawn_sequence: 0,
        },
        callback_tool_binding: test_callback_tool_binding(session_id),
        added_folder_reports: Arc::new(ClaudeAddedFolderReports::new(Arc::new(
            RecordingRunEngine::default(),
        ))),
        inspector_reads: Arc::default(),
        tool_servers: None,
        process_exit: OnceLock::new(),
        task_ended: SetOnce::new(),
        messaging_socket: None,
        relaunch_settled: None,
        mcp_server_readings: Mutex::new(
            crate::session::mcp_server_readings::ClaudeMcpServerReadings::new(
                Vec::new(),
                None,
                ClaudeMcpRestrictions::default(),
                Arc::default(),
            ),
        ),
        is_self_started_turn_interrupted: AtomicBool::new(false),
    }
}

impl ScriptedSession {
    /// A live session on `opus` at Ask whose process answers as scripted, with every approval port
    /// registered.
    pub(crate) async fn new() -> Self {
        Self::created_with(create_params).await
    }

    /// A live session as [`Self::new`] makes it, created with the params `params` builds for its
    /// session id.
    pub(crate) async fn created_with(
        params: impl FnOnce(SessionId) -> CreateSessionParams,
    ) -> Self {
        Self::create(params, None).await
    }

    // A live session created with the params `params` builds, its commands reaching `sets` where
    // given.
    async fn create(
        params: impl FnOnce(SessionId) -> CreateSessionParams,
        sets: Option<Arc<RunningCommandSets>>,
    ) -> Self {
        let ScriptedDriver {
            driver,
            starts,
            engine,
            ports,
            usage,
            attachments,
            wall_clock,
            relaunches,
            home,
            folder,
            database,
            services:
                DriverServices {
                    data_folder,
                    ports: driver_ports,
                    ..
                },
            ..
        } = ScriptedDriver::new();
        if let Some(sets) = sets {
            assert!(driver_ports.command_output.register(sets).is_ok());
        }
        // The process offers the session's model, so its start sets none.
        starts.script_initialize(ClaudeInitializeDeclaration {
            models: vec![ClaudeOfferedModel {
                value: "opus".to_owned(),
                resolved_model: None,
                display_name: None,
                supports_fast_mode: false,
                effort_levels: None,
            }],
            ..ClaudeInitializeDeclaration::default()
        });
        let channel = Arc::new(ScriptedChannel::default());
        starts.script_session(Arc::clone(&channel));
        let session_id = new_session_id();
        driver
            .create_session(params(session_id))
            .await
            .expect("the session opens");
        ScriptedDriver::wait_for_hooks_listing(&channel).await;
        let start_requests = channel.control_requests().len();
        let started = starts.take_started().pop().expect("a start was recorded");
        let parts = Arc::clone(driver.composed_parts().expect("the pieces are composed"));
        let establishment = &parts.establishment;
        let services = &establishment.task_services;
        let live = establishment
            .slots
            .live_session(session_id)
            .expect("the created session is live");
        let stream = establishment
            .streams
            .get(session_id)
            .expect("the created session has a stream");
        let control_frames = ClaudeControlFrameReader::new(
            ClaudeProcessAccount::default(),
            live.provider_session_id.clone(),
        );
        Self {
            driver,
            home,
            session_id,
            channel,
            engine,
            ports,
            attachments,
            usage,
            live,
            stream,
            start: parts.run_start.clone(),
            requests: Arc::clone(&services.requests),
            interventions: Arc::clone(&parts.interventions),
            wall_clock,
            price_list: Arc::clone(&driver_ports.price_list),
            data_folder,
            starts,
            relaunches,
            parts,
            started,
            control_frames: Mutex::new(control_frames),
            start_requests,
            _folder: folder,
            _database: database,
        }
    }

    /// The control requests written since the session's start wrote its own.
    pub(crate) fn control_requests_after_start(&self) -> Vec<Value> {
        self.channel
            .control_requests()
            .split_off(self.start_requests)
    }

    /// Hands the reader's next stream frame over, as the process wrote it.
    pub(crate) fn frame(&self, frame: &Value) {
        hand_scripted_frame(&self.started, &self.start.routes, self.session_id, frame);
    }

    /// Ends the session's process, as its reader would on an exit nothing asked for.
    pub(crate) fn exit(&self) {
        exit_scripted_process(&*self.started.listener);
    }

    /// Hands over a `control_request` the process sent.
    pub(crate) fn request(&self, request_id: &str, request: &Value) {
        let event = self.read_request(request_id, request);
        self.started.listener.take_request(event);
    }

    /// Hands over Claude Code's withdrawal of `request_id`.
    pub(crate) fn cancel(&self, request_id: &str) {
        let event = self.read_cancel(request_id);
        self.started.listener.take_request(event);
    }

    /// A `control_request` the process sent, as the reader reads it.
    pub(crate) fn read_request(
        &self,
        request_id: &str,
        request: &Value,
    ) -> ClaudeInboundRequestEvent {
        let text = serde_json::json!({
            "type": "control_request",
            "request_id": request_id,
            "request": request,
        })
        .to_string();
        lock(&self.control_frames)
            .read_request(&text)
            .expect("a test request reads")
    }

    /// Claude Code's withdrawal of `request_id`, as the reader reads it.
    pub(crate) fn read_cancel(&self, request_id: &str) -> ClaudeInboundRequestEvent {
        let text = serde_json::json!({
            "type": "control_cancel_request",
            "request_id": request_id,
        })
        .to_string();
        lock(&self.control_frames)
            .read_cancel(&text)
            .expect("a test withdrawal reads")
    }

    /// Holds the session's turn for a fresh lead run on `binding`, as a run's start does for the
    /// daemon's message.
    pub(crate) fn hold_lead_turn(&self, binding: &str) -> RunId {
        let run_id = new_run_id();
        self.start
            .routes
            .hold_turn(
                run_id,
                self.session_id,
                binding_id(binding),
                ClaudeTurnOpener::Daemon,
            )
            .expect("the session's turn is free");
        run_id
    }

    /// Binds a fresh child run for the helper `agent_id`, started beneath `parent_run_id`.
    pub(crate) fn bind_helper(&self, parent_run_id: RunId, agent_id: &str) -> RunId {
        let run_id = new_run_id();
        self.start.routes.bind_child_run(
            run_id,
            ClaudeChildRunRoute {
                role: None,
                turn_cap: None,
                turn_number: None,
                session_id: self.session_id,
                agent_id: SubagentId::new(agent_id.to_owned()).expect("a test helper id is an id"),
                parent_run_id,
                binding_id: binding_id("helper"),
                is_refused: false,
                is_effort_reported: false,
                backgrounded: Arc::default(),
            },
        );
        run_id
    }
}

/// Staged-change worktrees under a scratch folder of their own, on a spawner of their own.
fn scripted_staged_changes() -> StagedChangesWorktrees {
    StagedChangesWorktrees::new(
        &std::env::temp_dir().join("sidekicks-scripted-worktrees"),
        test_git_runner(),
    )
}

/// Hands `start` one stream frame as the reader would, releasing the turn's hold on
/// `session_id` first by the reader's own rule.
pub(crate) fn hand_scripted_frame(
    start: &ScriptedStartRecord,
    routes: &ClaudeRunRoutes,
    session_id: SessionId,
    frame: &Value,
) {
    let listener = &*start.listener;
    let text = start.frame_text(frame);
    let read = ClaudeStreamFrameRead::read(&text).expect("a test frame is an object");
    read.report_declarations(listener);
    let frame = ClaudeStreamFrame::read(text, read, listener);
    release_ended_turn(listener, routes, session_id, &frame);
    listener.take_frame(frame);
}

/// Ends the process `listener` reads, as its reader would on an exit nothing asked for: code 1,
/// its last error line its last words.
pub(crate) fn exit_scripted_process(listener: &dyn ClaudeProcessListener) {
    listener.take_exit(Ok(ProcessExit::Code(ProcessExitWithCode {
        exit_code: ExitCode::new(1).expect("one is a safe integer"),
        signal: None,
        silent_seconds: None,
        output_tail: FreeFormText::new("the process ended".to_owned()).expect("the tail fits"),
    })));
}

/// Lets every task run until all wait: on a paused clock the runtime advances time only once
/// nothing can run, so a short sleep returns after the session's task drained its queue.
pub(crate) async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

/// Awaits `wait` for at most `bound` of real time, `None` once that passes first. A paused clock
/// is no bound on work outside the runtime: it jumps to its next timer while a thread outside the
/// runtime works.
pub(crate) async fn await_within_wall_clock<Answer>(
    bound: Duration,
    wait: impl Future<Output = Answer>,
) -> Option<Answer> {
    let expired = Arc::new(Notify::new());
    let notifier = Arc::clone(&expired);
    std::thread::spawn(move || {
        std::thread::sleep(bound);
        notifier.notify_one();
    });
    tokio::select! {
        answer = wait => Some(answer),
        () = expired.notified() => None,
    }
}

// Opus 5.5's rates and `us` multiplier, beside the two models the list fixture keeps.
const OPUS_COPY: &[u8] =
    br#"{"m1": {"input_cost_per_token": 3e-06}, "seed-only": {"input_cost_per_token": 2e-06},
    "claude-opus-5-5": {"input_cost_per_token": 4e-06, "output_cost_per_token": 2e-05,
        "provider_specific_entry": {"us": 1.1}}}"#;

/// Registers in `price_list` a list in `scratch` with Opus 5.5's rates, run until `stop`, and
/// answers its stand-in server.
pub(crate) async fn register_claude_price_list(
    price_list: &PortRegistration<Arc<HeldPriceList>>,
    scratch: &TempDir,
    stop: &CancellationToken,
) -> Arc<ListServer> {
    let folder = scratch.path().join("price-list");
    let (held, server) = started_list(&folder, r#"W/"opus""#, OPUS_COPY, stop).await;
    price_list
        .register(held)
        .expect("the price list registers once");
    server
}
