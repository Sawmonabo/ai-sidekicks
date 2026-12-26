//! The session services the daemon's start builds once: the run engine with the approval side its
//! setup gate comes from, the pauses, the run queue and the interventions that close the engine's
//! cycles, the sessions' reads and stores, the self-naming, the questions and plans, a chat's file
//! versions, the code highlighter and the terminals, and what the drivers report to: the turn and
//! context readings, the usage record, the running commands, the idle sleep and the MCP status. The
//! follows the attachments start, and the idle sleep, begin once the start's recovery pass has
//! settled the runs.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use futures::future::BoxFuture;
use sidekicks_artifact::attachment_resolver::ArtifactAttachmentResolver;
use sidekicks_artifact::chat_file_versions::{ChatFileVersionSignals, ChatFileVersions};
use sidekicks_artifact::plans::service::PlansService;
use sidekicks_artifact::plans::verdict::PlanVerdicts;
use sidekicks_artifact::publish::ArtifactPublishService;
use sidekicks_artifact::validation::ArtifactPipeline;
use sidekicks_contracts::repo::mount::WorkspaceId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_mcp::status::McpServerStatusTracker;
use sidekicks_platforms::{Spawner, WallClock};
use sidekicks_policy::authorizer::Authorizer;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::background_work::BackgroundWorkForms;
use sidekicks_provider::command::running_set::{CommandEndingAppender, RunningCommandSets};
use sidekicks_provider::driver::ProviderAccountReader;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::process_identity::ProviderProcessIds;
use sidekicks_provider::run::posture::ExecutionPostureService;
use sidekicks_queue::changes::QueueChangeSignals;
use sidekicks_queue::memory_gate::MemoryGate;
use sidekicks_queue::provider_session::resumed_runs::ResumedRunsIngress;
use sidekicks_queue::provider_session::{
    ProviderSessionGitFolderReader, ProviderSessionOpeningComposer, ProviderSessions,
    ProviderSessionsDeps,
};
use sidekicks_queue::run_token_limit::RunTokenLimitReader;
use sidekicks_queue::service::answer_continue::HaltedRunRecord;
use sidekicks_queue::service::compaction::HoldSessionAwake;
use sidekicks_queue::service::undo::order::UndoService;
use sidekicks_queue::service::{RunQueue, RunQueueDeps};
use sidekicks_queue::undo::{UndoStops, UndoStopsDeps};
use sidekicks_session::agent_tree::sweep::AgentTreeSweep;
use sidekicks_session::auto_title::{SessionAutoTitle, SessionAutoTitling};
use sidekicks_session::changes::SessionChanges;
use sidekicks_session::checkpoints::command_windows::{CommandWindows, CommandWindowsDeps};
use sidekicks_session::checkpoints::edits::EditCheckpoints;
use sidekicks_session::checkpoints::put_back::CheckpointFiles;
use sidekicks_session::checkpoints::sweep::{CheckpointSweep, CheckpointSweepDeps};
use sidekicks_session::directory::list_feed::SessionListFeed;
use sidekicks_session::draft_store::SessionDraftStore;
use sidekicks_session::idle_sleep::openings::{SessionProcessFollower, SessionProcessWaker};
use sidekicks_session::idle_sleep::{IdleSleepError, SessionIdleSleep, SessionIdleSleepDeps};
use sidekicks_session::interventions::service::{InterventionService, InterventionServiceDeps};
use sidekicks_session::links::service::SessionLinkService;
use sidekicks_session::plan_holds::PlanHolds;
use sidekicks_session::questions::service::QuestionsService;
use sidekicks_session::readings::OpenSessions;
use sidekicks_session::readings::context::ContextReadings;
use sidekicks_session::readings::tool_call_status::ToolCallStatuses;
use sidekicks_session::readings::turn::TurnReadings;
use sidekicks_session::related::ranking::{RelatedRescoring, SessionRelatedRanking};
use sidekicks_session::run::binding_cursors::RunBindingCursors;
use sidekicks_session::run::engine::{RunEngine, RunEngineDeps};
use sidekicks_session::run::epochs::ExecutionEpochs;
use sidekicks_session::run::inbound::RunInboundDispatch;
use sidekicks_session::run::pause::RunPauseControl;
use sidekicks_session::run::provider_choice::ProviderChoiceResolver;
use sidekicks_session::run::provider_choice::held::HeldChoiceAnswers;
use sidekicks_session::run::turn_capture::TurnCapture;
use sidekicks_session::search::files::service::FileSearchService;
use sidekicks_session::service::SessionService;
use sidekicks_session::tags::SessionTagService;
use sidekicks_session::usage_record::UsageRecord;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_store::events::session::appender::SessionEventAppender;
use sidekicks_store::events::session::followers::{FollowerAttachment, SessionEventFollowers};
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;
use sidekicks_store::machine::local::LocalMachine;
use sidekicks_terminal::{CommandLine, Terminals};
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::turn_snapshot::command_capture::CommandCaptureService;
use sidekicks_workspace::git::turn_snapshot::repack::CapturePacking;
use sidekicks_workspace::git::turn_snapshot::service::TurnSnapshotService;
use sidekicks_workspace::git::worktree::occupancy::MountOccupancyReader;
use sidekicks_workspace::git::worktree::watch::WorkingFolderWatcher;
use sidekicks_workspace::lost_folder::LostFolderCheck;
use sidekicks_workspace::managed::service::ManagedWorkspaceService;
use sidekicks_workspace::managed::write_watcher::{ManagedWorkspaceReport, ManagedWritesWatermark};
use sidekicks_workspace::repo::mount::health::RepoMountHealthReprobe;
use sidekicks_workspace::run_setup_gates::RunSetupGate;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::daemon::configuration::ConfigurationStore;
use crate::daemon::machine_settings::file::MachineSettingsFile;
use crate::daemon::process::approvals::{
    ApprovalAttachments, ApprovalStart, Approvals, build_approvals, start_approval_attachments,
};
use crate::daemon::process::repo_services::RepoServices;
use crate::daemon::process::stop::TaskStopFailure;
use crate::highlight::colorer::{CodeHighlighter, CodeHighlighterOptions};
use crate::ipc::handlers::run::safety_holds::RunSafetyHolds;

/// What the session services are built from.
pub(crate) struct SessionServiceStart {
    /// The current tool memory limit is read when each wrapper requests a start.
    pub(crate) configuration: Arc<ConfigurationStore>,
    /// Also receives the runs a driver reopens on its own.
    pub(crate) resumed_runs: Arc<PortRegistration<Arc<dyn ResumedRunsIngress>>>,
    /// The daemon's one read pool.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// The daemon's one writer.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// The daemon's one event log.
    pub(crate) event_log: Arc<EventLogService>,
    /// The event log's followers, which the queue's run lifecycle and the draft store follow.
    pub(crate) followers: Arc<SessionEventFollowers>,
    /// Where each damaged session's log stops being readable.
    pub(crate) read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// The registered drivers.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// Each live run's posture, the engine's first setup gate.
    pub(crate) execution_postures: Arc<ExecutionPostureService>,
    /// Binds each repository-bound run to its working folder; the engine's gate before the
    /// approval side's, so its end runs after theirs.
    pub(crate) execution_root_gate: Arc<dyn RunSetupGate>,
    /// Each run's binding cursors over the runtime binding rows, which an opening opens and
    /// records and the session directory's relaunches open too.
    pub(crate) binding_cursors: Arc<RunBindingCursors>,
    /// The one set of epoch cursors, shared with the binding cursors and the inbound dispatch.
    pub(crate) epochs: Arc<Mutex<ExecutionEpochs>>,
    /// Composes a session's opening from its lead.
    pub(crate) compose_opening: ProviderSessionOpeningComposer,
    /// Reads a session's git folder.
    pub(crate) read_git_folder: ProviderSessionGitFolderReader,
    /// The identity of each session's provider process.
    pub(crate) processes: Arc<dyn ProviderProcessIds>,
    /// The gate every start waits its turn at.
    pub(crate) memory_gate: Arc<MemoryGate>,
    /// This machine, whose providers keep the rules made here.
    pub(crate) machine: LocalMachine,
    /// This machine's device, the actor of what the machine itself records.
    pub(crate) machine_device_id: DeviceId,
    /// The one bound on shell-line reads.
    pub(crate) shell_lines: Arc<ShellLineReadingBound>,
    /// The current machine settings. Each new decision takes one snapshot.
    pub(crate) live_settings:
        tokio::sync::watch::Receiver<sidekicks_contracts::machine::settings::MachineSettings>,
    /// Records a lead's explicit effort once the provider chooses its model.
    pub(crate) settings_file: Arc<MachineSettingsFile>,
    /// Every provider's background work, which the permission check refuses.
    pub(crate) background_work: Arc<BackgroundWorkForms>,
    /// The workflow actions' rules.
    pub(crate) authorizer: Arc<Authorizer>,
    /// The data folder selected by the daemon's lock.
    pub(crate) data_folder: sidekicks_store::data_folder::removal::RemovalRoot,
    /// The working folders an answer marks stale.
    pub(crate) working_folders: Arc<WorkingFolderWatcher>,
    /// The daemon's git, which lists a working folder for the `@` file search and reads whether a
    /// lost worktree's branch stands.
    pub(crate) git: GitRunner,
    /// The mounts' health re-probe, whose verdicts a send reads of its session's project folder.
    pub(crate) mount_health: Arc<RepoMountHealthReprobe>,
    /// Each workspace's preparation hold, which a send tries for a preparation a stop cut short.
    pub(crate) preparation_lock: Arc<KeyedLock<WorkspaceId>>,
    /// The turn snapshots, which each turn end's capture records through.
    pub(crate) snapshots: Arc<TurnSnapshotService>,
    /// The two captures around each command, which the command windows take.
    pub(crate) command_captures: Arc<CommandCaptureService>,
    /// The packing of the capture folders, which packs each command window's captures.
    pub(crate) packing: Arc<CapturePacking>,
    /// The session list's feed.
    pub(crate) list_feed: Arc<SessionListFeed>,
    /// The plan store's holds, the same the list feed was built over, which ending a run reads.
    pub(crate) plan_holds: Arc<dyn PlanHolds>,
    /// Stores a chat's versions through the same preview worker as uploads.
    pub(crate) pipeline: Arc<ArtifactPipeline>,
    /// The artifact store's publisher, which a plan's record is stored through.
    pub(crate) publisher: Arc<ArtifactPublishService>,
    /// The artifact store's attachment resolver, which the run queue hands a run's attachments.
    pub(crate) attachments: Arc<ArtifactAttachmentResolver>,
    /// The daemon's one occupancy reader, which reads who holds a chat's folder.
    pub(crate) occupancy: MountOccupancyReader,
    /// The chats' writes the managed workspaces' watch reports.
    pub(crate) workspace_writes: mpsc::Receiver<ManagedWorkspaceReport>,
    /// Where the recording of those writes keeps each instant the watch's walk caught up to, once
    /// every write sent ahead of it is recorded, a write held behind a tool call included.
    pub(crate) managed_writes_watermark: Arc<dyn ManagedWritesWatermark>,
    /// The daemon's wall clock.
    pub(crate) clock: Arc<dyn WallClock>,
    /// The thread every terminal child starts on.
    pub(crate) spawner: Spawner,
    /// The daemon's own program, whose `console` mode the terminals hand each console call to.
    pub(crate) daemon_program: PathBuf,
    /// The accounts each provider runs on, which run admission resolves a new run's account from.
    pub(crate) provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    /// The daemon's `Tokens per run`, which run admission admits each new lead run with.
    pub(crate) token_limits: Arc<PortRegistration<Arc<dyn RunTokenLimitReader>>>,
    /// The recovery status, where a lead whose continue failed on the daemon's side is halted.
    pub(crate) halted_runs: Arc<dyn HaltedRunRecord>,
    /// The program's scheduler, which runs the idle sleep's check and each scheduled wake.
    pub(crate) scheduler: Arc<Scheduler>,
    /// The one keeper of every MCP server binding's status.
    pub(crate) mcp_status: Arc<McpServerStatusTracker>,
    /// The run that records each MCP binding the status tracker first observes, ending once the
    /// tracker is let go; spawned with the services.
    pub(crate) mcp_first_observations: BoxFuture<'static, ()>,
    /// The daemon's stop, which refuses every provider start once begun.
    pub(crate) stop: CancellationToken,
}

/// The session services, each built once for the daemon's life.
pub(crate) struct SessionServices {
    /// The terminals; the stop drains them.
    pub(crate) terminals: Arc<Terminals>,
    /// The code highlighter; the stop stops it.
    pub(crate) highlighter: Arc<CodeHighlighter>,
    /// Records a chat's writes as versions until the workspaces' watch is gone; the stop takes it
    /// and waits for it.
    pub(crate) chat_version_recording: Option<JoinHandle<()>>,
    /// A chat's file versions.
    pub(crate) chat_versions: Arc<ChatFileVersions>,
    /// The queue; the stop waits for its work.
    pub(crate) queue: Arc<RunQueue>,
    /// Each session's provider process, which the session controls move.
    pub(crate) provider_sessions: Arc<ProviderSessions>,
    /// Where a resume hands the runs it named, which recovery's finalize registers on before the
    /// start serves anything.
    pub(crate) resumed_runs: Arc<PortRegistration<Arc<dyn ResumedRunsIngress>>>,
    /// Appends to a session's log, which the shell table's changes of holder go through.
    pub(crate) appender: Arc<SessionEventAppender>,
    /// The queues' change signals.
    pub(crate) signals: Arc<QueueChangeSignals>,
    /// Records, accepts and dispatches interventions.
    pub(crate) interventions: Arc<InterventionService>,
    /// Runs every undo in its one order.
    pub(crate) undo: Arc<UndoService>,
    /// Pauses and resumes runs.
    pub(crate) pauses: Arc<RunPauseControl>,
    /// Answers the choices a provider holds runs on.
    pub(crate) choices: Arc<ProviderChoiceResolver>,
    /// Each run's binding cursors, which follow the log so a run's end and a session's close
    /// drop them.
    pub(crate) binding_cursors: Arc<RunBindingCursors>,
    /// Where each provider delivery is attributed to its run and moves it.
    pub(crate) inbound_dispatch: Arc<RunInboundDispatch>,
    /// Each session's live safety holds, which the dispatch sends and the run state stream reads.
    pub(crate) run_safety_holds: Arc<RunSafetyHolds>,
    /// The `@` file search over each session's working folder; the stop waits for its listings.
    pub(crate) file_search: Arc<FileSearchService>,
    /// Starts, continues and ends runs.
    pub(crate) engine: Arc<RunEngine>,
    /// The approval side.
    pub(crate) approvals: Approvals,
    /// The sessions' reads.
    pub(crate) sessions: Arc<SessionService>,
    /// The session list's feed.
    pub(crate) list_feed: Arc<SessionListFeed>,
    /// The sessions' drafts.
    pub(crate) drafts: Arc<SessionDraftStore>,
    /// The sessions' tags.
    pub(crate) tags: Arc<SessionTagService>,
    /// The links between sessions.
    pub(crate) links: Arc<SessionLinkService>,
    /// The related sessions' ranking.
    pub(crate) related_ranking: Arc<SessionRelatedRanking>,
    /// The sessions' renames and name pushes; the stop waits for the pushes.
    pub(crate) changes: Arc<SessionChanges>,
    /// The sessions' self-naming.
    pub(crate) auto_title: Arc<SessionAutoTitle>,
    /// Records the checkout at each turn end; the start starts it and the stop waits for it.
    pub(crate) turn_capture: Arc<TurnCapture>,
    /// Keeps the copy of each file an agent's edit tool is about to write.
    pub(crate) edit_checkpoints: Arc<EditCheckpoints>,
    /// The captures around every command an agent runs; the start settles the windows the last
    /// stop left open, and the stop waits for every capture under way.
    pub(crate) command_windows: Arc<CommandWindows>,
    /// The sweep over every capture folder and owed folder, which the start schedules.
    pub(crate) checkpoint_sweep: Arc<CheckpointSweep>,
    /// The questions an agent asks the person.
    pub(crate) questions: Arc<QuestionsService>,
    /// The plans an agent hands over.
    pub(crate) plans: Arc<PlansService>,
    /// The plans' verdicts: their lock, settles and seed copies.
    pub(crate) plan_verdicts: Arc<PlanVerdicts>,
    /// The sessions the latest readings hold: the open ones, taken in at the start and at each
    /// create or rebuild that opens one.
    pub(crate) open_sessions: Arc<OpenSessions>,
    /// Each run's latest turn readings, released as the run ends.
    pub(crate) turn_readings: Arc<TurnReadings>,
    /// The status line under each running tool call, cleared as the call closes.
    pub(crate) tool_call_statuses: Arc<ToolCallStatuses>,
    /// Each session's latest context reading, released as the session closes.
    pub(crate) context_readings: Arc<ContextReadings>,
    /// Meters each provider reading and stops a run at its token limit.
    pub(crate) usage: Arc<UsageRecord>,
    /// Every session's running commands, each ending appended through the inbound dispatch.
    pub(crate) running_commands: Arc<RunningCommandSets>,
    /// Stops an idle session's process and wakes it; the start's attachments start it and their
    /// stop stops it.
    pub(crate) idle_sleep: Arc<SessionIdleSleep>,
    /// The one keeper of every MCP server binding's status, which each process's status producer
    /// reports to; the daemon's stop ends its first-observation drain through it.
    pub(crate) mcp_status: Arc<McpServerStatusTracker>,
    /// Records each MCP binding the status tracker first observes until the tracker is let go;
    /// the stop takes it, lets the services go and waits for it before the database closes.
    pub(crate) mcp_first_observations: Option<JoinHandle<()>>,
}

/// Why the session services could not be built.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionServiceStartError {
    /// The daemon's own program's path is not UTF-8, so the terminals cannot name it.
    #[error("the daemon's program path {} is not UTF-8", path.display())]
    ConsoleHelperProgram {
        /// The program's path.
        path: PathBuf,
    },
    /// The code highlighter's thread could not start.
    #[error("the code highlighter could not start")]
    Highlighter(#[source] std::io::Error),
}

/// The session services' follows of the log, held for the stop.
pub(crate) struct SessionAttachments {
    // Ends by drop, after the follows below have stopped.
    binding_cursors: FollowerAttachment,
    approvals: ApprovalAttachments,
    related_rescoring: RelatedRescoring,
    auto_titling: SessionAutoTitling,
}

/// Build the run engine first so approval holds reach it. Close the service cycles before
/// a run can end. Runs inside the daemon's runtime. Fails if the console helper cannot
/// be named or the highlighter cannot start.
pub(crate) fn build_session_services(
    start: SessionServiceStart,
) -> Result<SessionServices, SessionServiceStartError> {
    let SessionServiceStart {
        configuration,
        resumed_runs,
        reads,
        writer,
        event_log,
        followers,
        read_damaged_from_sequence,
        providers,
        execution_postures,
        execution_root_gate,
        binding_cursors,
        epochs,
        compose_opening,
        read_git_folder,
        processes,
        memory_gate,
        machine,
        machine_device_id,
        shell_lines,
        live_settings,
        settings_file,
        background_work,
        authorizer,
        data_folder: storage,
        working_folders,
        git,
        mount_health,
        preparation_lock,
        snapshots,
        command_captures,
        packing,
        list_feed,
        plan_holds,
        pipeline,
        publisher,
        attachments,
        occupancy,
        workspace_writes,
        managed_writes_watermark,
        clock,
        spawner,
        daemon_program,
        provider_accounts,
        token_limits,
        halted_runs,
        scheduler,
        mcp_status,
        mcp_first_observations,
        stop,
    } = start;
    let data_folder = storage.path().to_owned();
    // The fallible steps first, so a failure leaves no follow or task begun.
    let terminals = Arc::new(Terminals::new(
        spawner.clone(),
        console_helper(daemon_program)?,
    ));
    let highlighter = Arc::new(
        CodeHighlighter::start(CodeHighlighterOptions::for_this_machine())
            .map_err(SessionServiceStartError::Highlighter)?,
    );
    let appender = Arc::new(SessionEventAppender::new(
        Arc::clone(&event_log),
        SESSION_EVENT_VERSION.clone(),
    ));
    let turn_capture = Arc::new(TurnCapture::new(
        Arc::clone(&reads),
        Arc::clone(&read_damaged_from_sequence),
        snapshots,
        Arc::clone(&writer),
        data_folder.clone(),
    ));
    let edit_checkpoints = Arc::new(EditCheckpoints::new(
        git.clone(),
        Arc::clone(&reads),
        Arc::clone(&read_damaged_from_sequence),
        Arc::clone(&writer),
        data_folder.clone(),
        packing.folder_work().clone(),
    ));
    let sweep_packing = Arc::clone(&packing);
    let command_windows = Arc::new(CommandWindows::new(CommandWindowsDeps {
        appender: Arc::clone(&appender),
        file_writes: edit_checkpoints.file_writes.clone(),
        pool: Arc::clone(&reads),
        writer: Arc::clone(&writer),
        captures: command_captures,
        packing,
        data_folder: data_folder.clone(),
    }));
    let checkpoint_sweep = Arc::new(CheckpointSweep::new(CheckpointSweepDeps {
        reads: Arc::clone(&reads),
        writer: Arc::clone(&writer),
        packing: sweep_packing,
        data_folder: storage,
        clock: Arc::clone(&clock),
        windows: Arc::clone(&command_windows),
    }));
    // Taken before the watch moves on; the file search opens it with how each folder is followed.
    let folder_changes = working_folders.folder_change_feed();
    let chat_changes = Arc::downgrade(&working_folders);
    let approval_start = ApprovalStart {
        reads: Arc::clone(&reads),
        writer: Arc::clone(&writer),
        events: Arc::clone(&appender),
        working_folders,
        providers: Arc::clone(&providers),
        machine,
        shell_lines,
        live_settings,
        background_work,
        postures: Arc::clone(&execution_postures),
        authorizer,
        data_folder: data_folder.clone(),
        read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
    };
    let open_sessions = OpenSessions::new(&followers);
    let turn_readings = Arc::new(TurnReadings::new(Arc::clone(&reads), &open_sessions));
    let tool_call_statuses = Arc::new(ToolCallStatuses::new(Arc::clone(&reads), &open_sessions));
    let context_readings = Arc::new(ContextReadings::new(
        Arc::clone(&reads),
        Arc::clone(&writer),
        &open_sessions,
    ));
    let drafts = Arc::new(SessionDraftStore::new(
        Arc::clone(&reads),
        Arc::clone(&writer),
        &followers,
    ));
    // The run holds take the engine's `Weak`, and the engine takes the run-end gate as it is
    // built, so the approval side is built inside the engine's allocation and leaves it here.
    let mut built_approvals = None;
    let held_choice_answers = Arc::new(HeldChoiceAnswers::default());
    let engine = Arc::new_cyclic(|engine: &Weak<RunEngine>| {
        let approvals = build_approvals(engine.clone(), &approval_start);
        let mut built = RunEngine::new(
            RunEngineDeps {
                pool: Arc::clone(&reads),
                read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
                event_log: Arc::clone(&event_log),
                execution_postures: Arc::clone(&execution_postures),
                providers: Arc::clone(&providers),
                plan_holds,
                held_choice_answers: Arc::clone(&held_choice_answers),
                machine_device_id: machine_device_id.clone(),
            },
            engine.clone(),
        );
        // The end hooks run in reverse, so the approvals and turn readings are released before
        // this gate releases, sweeps and moves the run's folder.
        built.register_setup_gate(execution_root_gate);
        built.register_setup_gate(Arc::clone(&approvals.run_end) as Arc<dyn RunSetupGate>);
        // A run's end releases its turn readings, so their subscribers' streams finish.
        built.register_setup_gate(Arc::clone(&turn_readings) as Arc<dyn RunSetupGate>);
        built_approvals = Some(approvals);
        built
    });
    let approvals = built_approvals.expect("the engine's build built the approval side");
    let pauses = Arc::new(RunPauseControl::new(
        Arc::clone(&reads),
        Arc::clone(&engine),
        Arc::clone(&providers),
    ));
    let changes = Arc::new(SessionChanges::new(
        Arc::clone(&reads),
        Arc::clone(&event_log),
        Arc::clone(&providers),
    ));
    let run_safety_holds = RunSafetyHolds::new();
    let choices = Arc::new(ProviderChoiceResolver::new(
        Arc::clone(&reads),
        Arc::clone(&engine),
        Arc::clone(&providers),
        held_choice_answers,
    ));
    let inbound_dispatch = Arc::new(RunInboundDispatch::new(
        Arc::clone(&engine),
        epochs,
        Arc::clone(&run_safety_holds) as Arc<_>,
        Arc::clone(&event_log),
        Arc::clone(&choices),
    ));
    let usage = Arc::new(UsageRecord::new(
        Arc::clone(&reads),
        Arc::clone(&writer),
        Arc::clone(&read_damaged_from_sequence),
        Arc::clone(&inbound_dispatch),
        Arc::clone(&engine),
    ));
    let running_commands = Arc::new(
        RunningCommandSets::new(
            {
                let binding_cursors = Arc::clone(&binding_cursors);
                Arc::new(move |session_id: &SessionId| binding_cursors.current_binding(session_id))
            },
            Arc::clone(&inbound_dispatch) as Arc<dyn CommandEndingAppender>,
        )
        .with_memory_cap(Arc::clone(&appender), move || {
            configuration.current().tool_memory_cap_bytes
        }),
    );
    let idle_sleep = SessionIdleSleep::new(SessionIdleSleepDeps {
        pool: Arc::clone(&reads),
        writer: Arc::clone(&writer),
        providers: Arc::clone(&providers),
        read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
        transition_lock: Arc::clone(changes.transition_lock()),
        running_commands: Arc::clone(&running_commands),
        scheduler,
    });
    let questions = Arc::new(QuestionsService::new(
        Arc::clone(&appender),
        Arc::clone(&reads),
        Arc::clone(&writer),
        Arc::clone(&engine),
        Arc::clone(&providers),
    ));
    // The sweep stops through the interventions, which the queue over these sessions builds.
    let helper_sweep = Arc::new(PortRegistration::new("helper sweep"));
    let provider_sessions = Arc::new(ProviderSessions::new(ProviderSessionsDeps {
        machine_device_id,
        writer: Arc::clone(&writer),
        keep_resolved_effort: Arc::new(move |session_id, pick| {
            let file = Arc::clone(&settings_file);
            Box::pin(async move {
                if let Err(error) = file.keep_resolved_effort(session_id, pick).await {
                    tracing::warn!(
                        %session_id, %error,
                        "the resolved lead effort could not be kept as the last pick"
                    );
                }
            })
        }),
        data_folder,
        pool: Arc::clone(&reads),
        appender: Arc::clone(&appender),
        binding_cursors: Arc::clone(&binding_cursors),
        providers: Arc::clone(&providers),
        compose_opening,
        read_git_folder,
        transition_lock: Arc::clone(changes.transition_lock()),
        process_follower: Arc::clone(&idle_sleep) as Arc<dyn SessionProcessFollower>,
        execution_postures: Arc::clone(&execution_postures),
        resumed_runs: Arc::clone(&resumed_runs),
        orphaned_approvals: Arc::clone(&approvals.service) as Arc<_>,
        orphaned_questions: Arc::clone(&questions) as Arc<_>,
        helper_sweep: Arc::clone(&helper_sweep),
        read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
        stop,
    }));
    execution_postures
        .set_stored_postures(Arc::downgrade(&provider_sessions) as Weak<_>)
        .expect("a new posture service reads no stored level yet");
    idle_sleep
        .set_process_waker(Arc::downgrade(&provider_sessions) as Weak<dyn SessionProcessWaker>)
        .expect("a new idle sleep holds no process waker yet");
    let signals = Arc::new(QueueChangeSignals::new());
    let queue = RunQueue::new(RunQueueDeps {
        pool: Arc::clone(&reads),
        event_log: Arc::clone(&event_log),
        writer: Arc::clone(&writer),
        signals: Arc::clone(&signals),
        engine: Arc::clone(&engine),
        providers: Arc::clone(&providers),
        provider_sessions: Arc::clone(&provider_sessions),
        memory_gate,
        processes,
        pauses: Arc::clone(&pauses),
        followers,
        read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
        provider_accounts,
        token_limits,
        halted_runs,
        attachments,
        awake: Arc::clone(&idle_sleep) as Arc<dyn HoldSessionAwake>,
        lost_folders: Arc::new(LostFolderCheck::new(
            Arc::clone(&reads),
            git.clone(),
            mount_health,
            preparation_lock,
            Weak::clone(&chat_changes),
        )),
    });
    queue
        .on_seed_settled(changes.seed_settlement_listener())
        .expect("a new queue has no seed settlement listener");
    engine
        .set_interrupt_queue(Arc::downgrade(&queue) as Weak<_>)
        .expect("a new engine holds no run queue yet");
    engine
        .set_session_postures(Arc::downgrade(&provider_sessions) as Weak<_>)
        .expect("a new engine holds no posture source yet");
    let interventions = Arc::new(InterventionService::new(InterventionServiceDeps {
        pool: Arc::clone(&reads),
        engine: Arc::clone(&engine),
        providers: Arc::clone(&providers),
        queue: Arc::clone(&queue) as Arc<_>,
    }));
    engine
        .set_limit_interrupter(Arc::downgrade(&interventions) as Weak<_>)
        .expect("a new engine holds no interventions service yet");
    // The sweep reaches provider sessions through the queue, so they hold it weakly.
    let sweep = Arc::new(AgentTreeSweep::new(
        Arc::clone(&reads),
        Arc::clone(&providers),
        (*interventions).clone(),
        Arc::clone(&appender),
    ));
    helper_sweep
        .register(Arc::downgrade(&sweep))
        .expect("a new helper sweep port holds no sweep yet");
    let undo = Arc::new(UndoService::new(
        Arc::clone(&queue),
        Arc::clone(&interventions),
        UndoStops::new(UndoStopsDeps {
            pool: Arc::clone(&reads),
            event_log: Arc::clone(&event_log),
            providers: Arc::clone(&providers),
            read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
            running_commands: Arc::clone(&running_commands),
            sweep,
        }),
    ));
    let related_ranking = Arc::new(SessionRelatedRanking::new(
        Arc::clone(&reads),
        Arc::clone(&writer),
    ));
    let chat_versions = Arc::new(ChatFileVersions::new(
        Arc::clone(&appender),
        Arc::clone(&reads),
        occupancy,
        pipeline,
        spawner,
        clock,
        ChatFileVersionSignals {
            watermark: managed_writes_watermark,
            folders: chat_changes,
        },
    ));
    let chat_version_recording = {
        let chat_versions = Arc::clone(&chat_versions);
        tokio::spawn(async move {
            Box::pin(chat_versions.record_reported_writes(workspace_writes)).await;
        })
    };
    let mcp_first_observations = tokio::spawn(mcp_first_observations);
    Ok(SessionServices {
        terminals,
        highlighter,
        chat_version_recording: Some(chat_version_recording),
        chat_versions,
        queue,
        provider_sessions,
        resumed_runs,
        signals,
        interventions,
        undo,
        pauses,
        choices,
        binding_cursors,
        inbound_dispatch,
        run_safety_holds,
        file_search: Arc::new(FileSearchService::new(
            Arc::clone(&reads),
            git,
            folder_changes,
        )),
        sessions: Arc::new(SessionService::new(
            Arc::clone(&reads),
            read_damaged_from_sequence,
        )),
        list_feed,
        drafts,
        tags: Arc::new(SessionTagService::new(
            Arc::clone(&reads),
            Arc::clone(&writer),
        )),
        links: Arc::new(SessionLinkService::new(
            Arc::clone(&reads),
            writer,
            Arc::clone(&related_ranking),
        )),
        related_ranking,
        auto_title: Arc::new(SessionAutoTitle::new(
            Arc::clone(&reads),
            Arc::clone(&changes),
            providers,
        )),
        turn_capture,
        edit_checkpoints,
        command_windows,
        checkpoint_sweep,
        changes,
        questions,
        plan_verdicts: Arc::new(PlanVerdicts::new(
            Arc::clone(&publisher),
            Arc::clone(&appender),
            Arc::clone(&reads),
        )),
        plans: Arc::new(PlansService::new(publisher, Arc::clone(&appender), reads)),
        appender,
        engine,
        approvals,
        open_sessions,
        turn_readings,
        tool_call_statuses,
        context_readings,
        usage,
        running_commands,
        idle_sleep,
        mcp_status,
        mcp_first_observations: Some(mcp_first_observations),
    })
}

/// Attaches the binding cursors' follow of `followers`, which marks an ended run's cursors to drop
/// at its session's next binding. Called before the start's recovery pass, whose resumes end runs
/// on the bindings they open; the follow runs on the writer's pump.
pub(crate) fn follow_binding_cursors(
    services: &SessionServices,
    followers: &Arc<SessionEventFollowers>,
) -> FollowerAttachment {
    let binding_cursors = Arc::clone(&services.binding_cursors);
    followers.follow_all(move |event| binding_cursors.observe(event).map_err(Into::into))
}

/// Starts the idle sleep, which wakes each session its stored schedules name and checks every
/// session from then on, then the session services' other follows of `followers`: the approval
/// side's, the related sessions' rescoring and the self-naming; holds them beside
/// `binding_cursors`, the follow [`follow_binding_cursors`] attached. Called once the start's
/// recovery pass has settled the runs and the driver ports are registered, since a wake due at
/// once reads them, inside the daemon's runtime. Fails as the idle sleep's start fails, with no
/// other follow begun and `binding_cursors` detached.
pub(crate) async fn start_session_attachments(
    services: &SessionServices,
    followers: &Arc<SessionEventFollowers>,
    binding_cursors: FollowerAttachment,
) -> Result<SessionAttachments, IdleSleepError> {
    services.idle_sleep.start().await?;
    Ok(SessionAttachments {
        binding_cursors,
        approvals: start_approval_attachments(&services.approvals, followers),
        related_rescoring: services.related_ranking.start(followers),
        auto_titling: services.auto_title.start(followers),
    })
}

impl SessionAttachments {
    /// Stops the idle sleep, waiting for each session's stop or wake under way, so it runs before
    /// the scheduler's stop and the drivers' shutdown, the daemon's stop storing each awake
    /// session's kept fires later, just before the drivers shut down; then stops every follow and
    /// waits for the work under way, the file search's listings and the usage record's token-limit
    /// stops among it, and ends `workspaces`' watch, then waits for every write it already sent to
    /// be recorded; answers each task that ended abnormally, every one having stopped.
    pub(crate) async fn stop(
        self,
        services: &mut SessionServices,
        workspaces: &ManagedWorkspaceService,
    ) -> Vec<TaskStopFailure> {
        let Self {
            binding_cursors,
            approvals,
            related_rescoring,
            auto_titling,
        } = self;
        if let Err(error) = services.changes.voice.close(None).await {
            tracing::error!(
                error = &error as &(dyn std::error::Error + 'static),
                "could not settle voice during shutdown"
            );
        }
        services.idle_sleep.stop().await;
        let recording = services.chat_version_recording.take();
        let chat_versions = async {
            let recount = workspaces.stop().await;
            // The watch's end closes the writes' channel, so the recording ends on its own.
            let recorded = match recording {
                Some(recording) => recording.await,
                None => Ok(()),
            };
            (recount, recorded)
        };
        let (mut failures, rescoring, (), (), (), (recount, recorded)) = tokio::join!(
            approvals.stop(&services.approvals),
            related_rescoring.stop(),
            auto_titling.stop(),
            services.file_search.stop(),
            services.usage.stop(),
            chat_versions,
        );
        for (task, stopped) in [
            ("related sessions' rescoring", rescoring),
            ("chats' file recount", recount),
            ("chat version recording", recorded),
        ] {
            if let Err(error) = stopped {
                failures.push(TaskStopFailure { task, error });
            }
        }
        drop(binding_cursors);
        failures
    }
}

// The daemon's own `console` mode of `daemon_program`, which the terminals hand each console call
// to.
fn console_helper(daemon_program: PathBuf) -> Result<CommandLine, SessionServiceStartError> {
    let program = daemon_program
        .into_os_string()
        .into_string()
        .map_err(|path| SessionServiceStartError::ConsoleHelperProgram { path: path.into() })?;
    Ok(sidekicks_shell::console::command(program))
}

impl SessionServices {
    /// Close command windows left by an interrupted run before recovery can open new ones.
    pub(super) async fn settle_command_windows(&self) {
        match self.command_windows.settle_open_windows().await {
            Ok(settled) if settled > 0 => {
                tracing::info!(
                    settled,
                    "the command windows the last stop left open closed uncovered"
                );
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the command windows the last stop left open could not be settled"
            ),
        }
    }

    /// Shares captures and checkout leases between forks and undo.
    pub(crate) fn checkpoint_files(
        &self,
        reads: &Arc<DatabaseReadPool>,
        data_folder: &Path,
        repo: &RepoServices,
    ) -> Arc<CheckpointFiles> {
        Arc::new(CheckpointFiles {
            reads: Arc::clone(reads),
            windows: Arc::clone(&self.command_windows),
            turn_capture: Arc::clone(&self.turn_capture),
            data_folder: data_folder.to_path_buf(),
            checkout_lock: Arc::clone(&repo.checkout_lock),
            folder_work: repo.packing.folder_work().clone(),
        })
    }
}

#[cfg(test)]
mod tests;
