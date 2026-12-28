//! The serving socket's methods and the gates in front of them: every table registered once, by
//! its owner, then, over the frozen registry, the chain a call passes through, the handshake's gate
//! first and the registry last.

use std::sync::Arc;

use sidekicks_approval::service::ApprovalService;
use sidekicks_artifact::staging::StagedAttachmentStore;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_ipc::in_flight_mutations::InFlightMutations;
use sidekicks_ipc::presence::PresenceRegister;
use sidekicks_ipc::protocol_negotiation::ProtocolNegotiator;
use sidekicks_ipc::registry::{Dispatch, MethodRegistry, MethodRegistryBuilder, RegistrationError};
use sidekicks_mcp::client::McpClient;
use sidekicks_queue::provider_session::auto_memory::SessionInspector;
use sidekicks_recovery::damaged_history::DamagedHistory;
use sidekicks_recovery::status::RecoveryStatusTracker;
use sidekicks_recovery::write_gate::RecoveryWriteGate;
use sidekicks_session::addresses::SessionInboxAddresses;
use sidekicks_session::attention::delivery::digest::EmailDigest;
use sidekicks_session::attention::delivery::web_address::sender::WebAddressSender;
use sidekicks_session::attention::service::AttentionService;
use sidekicks_session::changes::SessionChanges;
use sidekicks_session::convert::SessionConversion;
use sidekicks_session::create::SessionCreation;
use sidekicks_session::directory::list_feed::SessionListFeed;
use sidekicks_session::draft_store::SessionDraftStore;
use sidekicks_session::groups::service::SessionGroupService;
use sidekicks_session::links::service::SessionLinkService;
use sidekicks_session::questions::service::QuestionsService;
use sidekicks_session::readings::context::ContextReadings;
use sidekicks_session::readings::tool_call_status::ToolCallStatuses;
use sidekicks_session::readings::turn::TurnReadings;
use sidekicks_session::related::ranking::SessionRelatedRanking;
use sidekicks_session::review_note::store::SessionReviewNoteStore;
use sidekicks_session::service::SessionService;
use sidekicks_session::staged_attachments::StagedAttachments;
use sidekicks_session::tags::SessionTagService;
use sidekicks_session::working_folder::SessionWorkingFolders;
use sidekicks_shell::table::ShellTable;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::keyed_wait::KeyedWaits;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_workspace::clone::service::CloneService;
use sidekicks_workspace::execution_root::ExecutionRootService;
use sidekicks_workspace::folder::list::FolderListService;
use sidekicks_workspace::git::worktree::branch_list::BranchListReader;
use sidekicks_workspace::git::worktree::watch::WorkingFolderWatcher;
use sidekicks_workspace::project::list_feed::ProjectListFeed;
use sidekicks_workspace::project::service::ProjectService;
use sidekicks_workspace::service::WorkspaceService;

use crate::daemon::app_diagnostic_methods::register_app_diagnostic_methods;
use crate::daemon::backup::methods::{BackupMethodsDeps, register_backup_methods};
use crate::daemon::config_methods::{ConfigMethodsDeps, register_config_methods};
use crate::daemon::crash::methods::register_crash_methods;
use crate::daemon::data_methods::{DataMethodsDeps, register_data_methods};
use crate::daemon::lifecycle_methods::{
    LifecycleMethodsDeps, ServingAdmission, register_lifecycle_methods,
};
use crate::daemon::machine_settings::file::MachineSettingsFile;
use crate::daemon::machine_settings::methods::{
    MachineSettingsMethodsDeps, register_machine_settings_methods,
};
use crate::daemon::process::damage_gate::{DamageReportGate, DispatchDamageWatch};
use crate::daemon::process::jobs::IdleMemoryCollect;
use crate::daemon::process::workspace_services::{RepoMountMethods, WorktreeMethods};
use crate::daemon::retention_methods::{RetentionMethodsDeps, register_retention_methods};
use crate::daemon::status_methods::{StatusMethodsDeps, register_status_methods};
use crate::highlight::colorer::CodeHighlighter;
use crate::ipc::handlers::agent::command::register_command_methods;
use crate::ipc::handlers::agent::config::register_agent_config_update;
use crate::ipc::handlers::agent::subscribe::register_agent_subscribe;
use crate::ipc::handlers::agent::tool_call_status::register_tool_call_status_subscribe;
use crate::ipc::handlers::agent::turn::register_turn_methods;
use crate::ipc::handlers::approval::register_approval_methods;
use crate::ipc::handlers::attention::register_attention_methods;
use crate::ipc::handlers::driver::lead::register_lead_read;
use crate::ipc::handlers::driver::settings::register_provider_settings;
use crate::ipc::handlers::driver::{DriverMethodSources, register_driver_methods};
use crate::ipc::handlers::highlight::register_highlight_read;
use crate::ipc::handlers::machine::folder::register_machine_folders;
use crate::ipc::handlers::mcp::{McpMethodSources, register_mcp_methods};
use crate::ipc::handlers::presence::register_presence_methods;
use crate::ipc::handlers::project::clone::register_project_clone_methods;
use crate::ipc::handlers::project::register_project_methods;
use crate::ipc::handlers::provider_account::{
    ProviderAccountMethodSources, register_provider_account_methods,
};
use crate::ipc::handlers::question::register_questions;
use crate::ipc::handlers::repo::branches::register_repo_branches;
use crate::ipc::handlers::repo::diff::Review;
use crate::ipc::handlers::repo::hosting::{GitHosts, register_git_hosts};
use crate::ipc::handlers::repo::mount::register_repo_mounts;
use crate::ipc::handlers::run::child::register_child_run_controls;
use crate::ipc::handlers::run::control::register_run_control;
use crate::ipc::handlers::run::queue::register_run_queue;
use crate::ipc::handlers::run::safety_holds::RunSafetyHolds;
use crate::ipc::handlers::run::state::register_run_state_subscribe;
use crate::ipc::handlers::session::attachments::{
    SessionAttachmentMethods, register_session_attachments,
};
use crate::ipc::handlers::session::changes::register_session_changes;
use crate::ipc::handlers::session::context::register_context_subscribe;
use crate::ipc::handlers::session::controls::{SessionControlMethods, register_session_controls};
use crate::ipc::handlers::session::convert::register_session_convert;
use crate::ipc::handlers::session::create::register_session_create;
use crate::ipc::handlers::session::draft::register_session_draft;
use crate::ipc::handlers::session::event_subscribe::register_session_event_subscribe;
use crate::ipc::handlers::session::fork::register_fork;
use crate::ipc::handlers::session::goal::register_session_goal_methods;
use crate::ipc::handlers::session::group::register_session_groups;
use crate::ipc::handlers::session::import::{SessionImports, register_import_methods};
use crate::ipc::handlers::session::inspector::register_session_inspector;
use crate::ipc::handlers::session::links::register_session_links;
use crate::ipc::handlers::session::list::register_session_list;
use crate::ipc::handlers::session::max_steps::register_session_max_steps;
use crate::ipc::handlers::session::mcp_servers::{McpServerMethods, register_mcp_servers};
use crate::ipc::handlers::session::read::register_session_read;
use crate::ipc::handlers::session::recovery::register_session_recovery_methods;
use crate::ipc::handlers::session::restart::register_session_restart;
use crate::ipc::handlers::session::restore::{RestoreMethods, register_restore};
use crate::ipc::handlers::session::review_note::register_session_review_notes;
use crate::ipc::handlers::session::search::{SessionSearchMethods, register_session_search};
use crate::ipc::handlers::session::snapshots::{
    SessionSnapshotSources, register_session_snapshots,
};
use crate::ipc::handlers::session::tags::register_session_tags;
use crate::ipc::handlers::session::webhooks::register_session_webhooks;
use crate::ipc::handlers::session::working_folder::register_session_working_folder;
use crate::ipc::handlers::terminal::{register_terminal_methods, register_terminal_write};
use crate::ipc::handlers::transcript::register_transcript_reads;
use crate::ipc::handlers::workspace::register_workspaces;
use crate::ipc::handlers::worktree::register_worktrees;
use crate::orchestration::goal_service::SessionGoals;
use crate::orchestration::provider_switch::ProviderSwitches;
use sidekicks_session::create::fork::SessionForks;

/// Every service the method tables take, each table's own inputs where its owner bundles them.
pub(crate) struct MethodTableServices {
    /// The hosted account and its one pending sign-in.
    pub(crate) hosted_account: Arc<crate::hosted_account::HostedSignIn>,
    /// Copies provider conversations into new sessions.
    pub(crate) imports: Arc<SessionImports>,
    /// The status read's inputs.
    pub(crate) status: StatusMethodsDeps,
    /// The lifecycle verbs' inputs: the flush and the stop's acceptance.
    pub(crate) lifecycle: LifecycleMethodsDeps,
    /// Filled with the admission gate before the serving socket takes its first call.
    pub(crate) in_flight: ServingAdmission,
    /// The retention methods' inputs.
    pub(crate) retention: RetentionMethodsDeps,
    /// The backup methods' inputs.
    pub(crate) backups: BackupMethodsDeps,
    /// The configuration methods' inputs.
    pub(crate) config: ConfigMethodsDeps,
    /// The machine settings methods' inputs.
    pub(crate) machine_settings: MachineSettingsMethodsDeps,
    /// The data export and erase methods' inputs.
    pub(crate) data: DataMethodsDeps,
    /// The daemon's data folder, whose crash reports the crash methods read.
    pub(crate) data_folder: RemovalRoot,
    /// The driver methods' sources.
    pub(crate) driver_methods: Arc<DriverMethodSources>,
    /// Run admission, approvals and control methods.
    pub(crate) runs: crate::daemon::process::method_inputs::RunMethods,
    /// Saved agent edits and subscriptions.
    pub(crate) definitions: crate::ipc::handlers::agent::definition::DefinitionMethods,
    /// The agent switches shared by live updates and run admission.
    pub(crate) switches: Arc<ProviderSwitches>,
    /// Each run's latest turn readings, which the turn subscriptions follow.
    pub(crate) turn_readings: Arc<TurnReadings>,
    /// The status line under each running tool call, which the tool call status subscription
    /// follows.
    pub(crate) tool_call_statuses: Arc<ToolCallStatuses>,
    /// Each session's latest context reading, which the context subscription follows.
    pub(crate) context_readings: Arc<ContextReadings>,
    /// Subscription wakes for costs recorded outside of the event log.
    pub(crate) receipts: KeyedWaits<SessionId, ()>,
    /// Provider command checks shared with install jobs.
    pub(crate) installations: Arc<crate::ipc::handlers::driver::installation::Installations>,
    /// The event log, which the session and run-state subscriptions read.
    pub(crate) event_log: Arc<EventLogService>,
    /// The `mcp.*` methods' sources.
    pub(crate) mcp_methods: McpMethodSources,
    /// Each session's live safety holds.
    pub(crate) run_safety_holds: Arc<RunSafetyHolds>,
    /// The sessions, which the transcript reads go through.
    pub(crate) sessions: Arc<SessionService>,
    /// Each session's draft.
    pub(crate) drafts: Arc<SessionDraftStore>,
    /// The page snapshots used to stage marks.
    pub(crate) browser:
        Arc<sidekicks_browser::host::Browser<crate::ipc::local_gateway::page_host::PageHostRole>>,
    /// Each session's staged files.
    pub(crate) staged_attachments: Arc<StagedAttachmentStore>,
    /// Every session's inbox addresses, which the session read lays in.
    pub(crate) inbox_addresses: Arc<SessionInboxAddresses>,
    /// This machine's own device, the only caller whose paths a stage copies.
    pub(crate) machine_device_id: DeviceId,
    /// Each session's tags.
    pub(crate) tags: Arc<SessionTagService>,
    /// The project sessions' named groups.
    pub(crate) session_groups: Arc<SessionGroupService>,
    /// The links between sessions.
    pub(crate) links: Arc<SessionLinkService>,
    /// The ranking of a session's related sessions.
    pub(crate) related_ranking: Arc<SessionRelatedRanking>,
    /// The session list's feed.
    pub(crate) list_feed: Arc<SessionListFeed>,
    /// The questions card's service.
    pub(crate) questions: Arc<QuestionsService>,
    /// The approval cards' service, which a stage asks whether a card waits on the person.
    pub(crate) approvals: Arc<ApprovalService>,
    /// The sessions whose history is damaged.
    pub(crate) damaged_history: Arc<DamagedHistory>,
    /// The code highlighter.
    pub(crate) highlighter: Arc<CodeHighlighter>,
    /// Each session's shells, which the terminal methods open, follow, write to and close.
    pub(crate) shells: Arc<ShellTable>,
    /// The sessions' renames and name pushes.
    pub(crate) session_changes: Arc<SessionChanges>,
    /// The tool servers' client, which closes a session's connections once the session closes.
    pub(crate) mcp_client: Arc<McpClient>,
    /// Each session's review notes.
    pub(crate) review_notes: Arc<SessionReviewNoteStore>,
    /// Verifies the comparison that offered a new note's line.
    pub(crate) review: Arc<Review>,
    /// The session's undo service and its file store.
    pub(crate) restore: RestoreMethods,
    /// Copies at the selected message.
    pub(crate) forks: Arc<SessionForks>,
    /// The snapshot list's sources.
    pub(crate) session_snapshots: SessionSnapshotSources,
    /// The session and file search methods' inputs.
    pub(crate) session_search: SessionSearchMethods,
    /// Reads and changes the goal of one addressed agent.
    pub(crate) session_goals: Arc<SessionGoals>,
    /// The session controls' inputs: the level, the mode, side questions, reviews and the
    /// command list.
    pub(crate) session_controls: SessionControlMethods,
    /// Reads provider memory and hooks and applies the session switch.
    pub(crate) session_inspector: Arc<SessionInspector>,
    /// The writer for session step bounds and for flushing and following admitted work.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// What a session's server methods read and act through.
    pub(crate) mcp_servers: McpServerMethods,
    /// Hosting tools and the machine’s registered git hosts.
    pub(crate) git_hosts: GitHosts,
    /// Lists a repository's branches.
    pub(crate) branches: Arc<BranchListReader>,
    /// Follows a session's working folder.
    pub(crate) working_folders: Arc<WorkingFolderWatcher>,
    /// The projects' edits.
    pub(crate) projects: Arc<ProjectService>,
    /// The live projects list.
    pub(crate) project_list_feed: Arc<ProjectListFeed>,
    /// Skills, kept current by the machine's file watches.
    pub(crate) skills: Arc<sidekicks_agent::skill::SkillLibrary>,
    /// The clones into projects, or why the clone service could not start, which each clone verb
    /// then answers.
    pub(crate) clones: Result<Arc<CloneService>, String>,
    /// Lists the machine's folders for another device's folder chooser.
    pub(crate) machine_folders: (
        Arc<FolderListService>,
        Arc<sidekicks_store::database::connection::read_pool::DatabaseReadPool>,
    ),
    /// The devices' heartbeats.
    pub(crate) presence: Arc<PresenceRegister>,
    /// The attention entries' projection, banner settles and seen marks.
    pub(crate) attention: Arc<AttentionService>,
    /// The web address's sender, which the delivery methods run on.
    pub(crate) web_address_sender: Arc<WebAddressSender>,
    /// Sends scheduled and test emails.
    pub(crate) email_digest: Arc<EmailDigest>,
    /// The repository mount methods' inputs.
    pub(crate) repo_mounts: RepoMountMethods,
    /// The workspace lifecycle, which binds a session to a mount and lists its workspaces.
    pub(crate) workspaces: Arc<WorkspaceService>,
    /// Prepares a workspace's execution root.
    pub(crate) execution_roots: Arc<ExecutionRootService>,
    /// The worktree methods' inputs.
    pub(crate) worktree_methods: WorktreeMethods,
    /// Creates sessions.
    pub(crate) session_creation: Arc<SessionCreation>,
    /// Turns chats into projects.
    pub(crate) session_conversion: Arc<SessionConversion>,
    /// Moves a session to another tree of its repository.
    pub(crate) session_working_folders: Arc<SessionWorkingFolders>,
    /// The machine settings file, where a create keeps the last lead pick.
    pub(crate) machine_settings_file: Arc<MachineSettingsFile>,
    /// What the provider account methods act through.
    pub(crate) provider_accounts: ProviderAccountMethodSources,
}

/// The chain a call on the serving socket passes through, and its gate that records mutating calls,
/// which the flush and the stop wait on.
pub(crate) struct GateChain {
    /// The outermost gate, which the gateway dispatches every call to.
    pub(crate) dispatch: Arc<dyn Dispatch>,
    /// The gate that records every mutating call while it runs.
    pub(crate) in_flight: Arc<InFlightMutations>,
}

/// Registers every method table on `builder`, each once, grouped by owner: the daemon's own, its
/// data, the drivers, the provider accounts, the approvals, the runs and their agents' commands
/// and turns, the MCP servers, the sessions, attention, the repositories, the projects, the
/// folders, workspaces and worktrees, the sessions' create and convert, the machine's folders and
/// the devices present. The handshake, the subscriptions' cancel, the artifact store's table and
/// the callback tools' list, which waits on the tool server, are registered by the start beside
/// them. Fails when a method is registered twice.
pub(crate) fn register_method_tables(
    builder: &mut MethodRegistryBuilder,
    services: MethodTableServices,
) -> Result<(), RegistrationError> {
    register_status_methods(builder, services.status)?;
    crate::ipc::handlers::account::register(builder, services.hosted_account)?;
    register_lifecycle_methods(builder, &services.lifecycle)?;
    crate::daemon::idle_restart::register(
        builder,
        services.in_flight,
        &services.lifecycle,
        &services.event_log,
        &services.writer,
        &services.driver_methods,
        &services.shells,
    )?;
    register_app_diagnostic_methods(builder)?;
    register_crash_methods(builder, services.data_folder)?;
    register_config_methods(builder, services.config)?;
    register_machine_settings_methods(builder, services.machine_settings)?;
    register_backup_methods(builder, services.backups)?;
    register_retention_methods(builder, services.retention)?;
    register_data_methods(builder, services.data)?;
    register_driver_methods(builder, &services.driver_methods)?;
    register_lead_read(
        builder,
        &services.driver_methods,
        &services.session_creation,
        &services.machine_settings_file,
        &services.context_readings,
        &services.session_controls.provider_sessions,
    )?;
    register_provider_settings(
        builder,
        &services.driver_methods,
        &services.machine_settings_file,
        &services.installations,
        &services.provider_accounts.publisher,
        &services.context_readings,
    )?;
    register_provider_account_methods(builder, services.provider_accounts)?;
    register_approval_methods(builder, &services.runs.approvals)?;
    crate::ipc::handlers::agent::definition::register_definitions(builder, services.definitions)?;
    register_agent_subscribe(builder, &services.switches, &services.event_log)?;
    register_agent_config_update(
        builder,
        services.switches,
        Arc::clone(&services.runs.controls.interventions),
        services.runs.queue.queue.admission(),
    )?;
    register_run_control(builder, &services.runs.controls)?;
    register_child_run_controls(builder, services.runs.children, &services.runs.queue)?;
    register_run_queue(builder, &services.runs.queue)?;
    register_command_methods(builder, &services.runs.commands)?;
    register_turn_methods(builder, &services.turn_readings)?;
    register_tool_call_status_subscribe(builder, &services.tool_call_statuses)?;
    register_run_state_subscribe(
        builder,
        Arc::clone(&services.event_log),
        services.run_safety_holds,
    )?;
    register_transcript_reads(
        builder,
        Arc::clone(&services.sessions),
        Arc::clone(&services.session_search.index),
        Arc::clone(&services.runs.commands),
    )?;
    register_import_methods(builder, services.imports)?;
    register_session_list(builder, Arc::clone(&services.list_feed))?;
    register_mcp_methods(builder, services.mcp_methods)?;
    register_session_event_subscribe(builder, services.event_log)?;
    register_session_draft(builder, Arc::clone(&services.drafts))?;
    register_session_read(
        builder,
        services.sessions,
        services.list_feed,
        Arc::clone(&services.drafts),
        Arc::clone(&services.staged_attachments) as Arc<dyn StagedAttachments>,
        Arc::clone(&services.inbox_addresses),
    )?;
    let mcp_servers = Arc::new(services.mcp_servers);
    let attachments = Arc::new(SessionAttachmentMethods {
        turns: KeyedLock::default(),
        signals: Arc::clone(&services.runs.queue.signals),
        store: services.staged_attachments,
        drafts: services.drafts,
        servers: Arc::clone(&mcp_servers),
        approvals: services.approvals,
        questions: Arc::clone(&services.questions),
        machine_device_id: services.machine_device_id,
    });
    crate::ipc::handlers::preview::marks::register(
        builder,
        services.browser,
        Arc::clone(&attachments),
    )?;
    register_session_attachments(builder, attachments)?;
    register_session_changes(builder, services.session_changes, services.mcp_client)?;
    register_session_review_notes(builder, services.review_notes, services.review)?;
    register_restore(builder, services.restore)?;
    register_fork(builder, services.forks)?;
    register_session_snapshots(builder, services.session_snapshots)?;
    register_session_search(
        builder,
        services.session_search,
        Arc::clone(&services.workspaces),
    )?;
    register_context_subscribe(
        builder,
        Arc::clone(&services.context_readings),
        services.inbox_addresses,
        Arc::clone(&services.tags),
        services.receipts,
        Arc::clone(&services.runs.queue.queue),
    )?;
    register_session_restart(
        builder,
        Arc::clone(&services.session_controls.provider_sessions),
    )?;
    register_session_goal_methods(
        builder,
        services.session_goals,
        Arc::clone(&services.session_controls.provider_sessions),
    )?;
    register_session_webhooks(builder, Arc::clone(&services.runs.queue.messages))?;
    register_session_controls(
        builder,
        services.session_controls,
        services.context_readings,
        Arc::clone(&services.machine_settings_file),
    )?;
    register_session_inspector(builder, services.session_inspector)?;
    register_session_max_steps(builder, services.writer)?;
    register_mcp_servers(builder, mcp_servers)?;
    register_session_tags(builder, services.tags)?;
    register_session_groups(builder, services.session_groups)?;
    register_session_links(builder, services.links, services.related_ranking)?;
    register_session_recovery_methods(builder, services.damaged_history)?;
    register_attention_methods(
        builder,
        services.attention,
        services.web_address_sender,
        services.email_digest,
    )?;
    register_questions(
        builder,
        services.questions,
        Arc::clone(&services.runs.queue.queue),
    )?;
    register_highlight_read(builder, services.highlighter)?;
    register_terminal_write(builder, services.shells.input_lookup())?;
    register_terminal_methods(builder, services.shells)?;
    register_git_hosts(builder, services.git_hosts)?;
    register_repo_branches(builder, services.branches)?;
    register_session_working_folder(
        builder,
        services.session_working_folders,
        Arc::clone(&services.runs.queue.messages),
        services.working_folders,
    )?;
    register_project_methods(builder, services.projects, services.project_list_feed)?;
    register_project_clone_methods(builder, services.clones)?;
    crate::ipc::handlers::plugin::register_plugin_methods(builder, services.skills.plugins())?;
    crate::ipc::handlers::skill::register_skill_methods(builder, &services.skills)?;
    register_repo_mounts(builder, services.repo_mounts)?;
    register_workspaces(builder, services.workspaces, services.execution_roots)?;
    register_worktrees(builder, services.worktree_methods)?;
    register_session_create(
        builder,
        services.session_creation,
        services.machine_settings_file,
        services.runs.queue.queue,
    )?;
    register_session_convert(builder, services.session_conversion)?;
    register_machine_folders(builder, services.machine_folders)?;
    register_presence_methods(builder, services.presence)
}

/// Builds, over the frozen `registry`, the chain a call passes: the handshake's gate, then the
/// recovery's write gate, then the record of mutating calls, then the damage report, then the
/// registry. In-flight accounting and ordered admission precede the asynchronous ownership
/// read, so a flush waits even for pending checks. Every handler failure reaches `damage`,
/// and `idle_memory` waits while any call runs.
pub(crate) fn gate_chain(
    negotiator: &Arc<ProtocolNegotiator>,
    registry: &Arc<MethodRegistry>,
    status: Arc<RecoveryStatusTracker>,
    pool: Arc<DatabaseReadPool>,
    damage: DispatchDamageWatch,
    idle_memory: &Arc<IdleMemoryCollect>,
) -> GateChain {
    let damage_reports: Arc<dyn Dispatch> = Arc::new(DamageReportGate::new(
        Arc::clone(registry) as Arc<dyn Dispatch>,
        damage,
        Arc::clone(idle_memory),
    ));
    let in_flight = Arc::new(InFlightMutations::new(damage_reports, Arc::clone(registry)));
    let write_gate: Arc<dyn Dispatch> = Arc::new(RecoveryWriteGate::new(
        Arc::clone(&in_flight) as Arc<dyn Dispatch>,
        Arc::clone(registry),
        status,
        pool,
    ));
    GateChain {
        dispatch: Arc::new(negotiator.gate(write_gate, Arc::clone(registry))),
        in_flight,
    }
}
