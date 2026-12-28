//! Dependencies of the method tables and the services the daemon keeps after registration.

use crate::agent_tools::executor::OfferedSessionTools;
use crate::daemon::artifact_methods::ArtifactMethods;
use crate::daemon::backup::run::Backups;
use crate::daemon::bun::BunInstall;
use crate::daemon::configuration::ConfigurationStore;
use crate::daemon::lifecycle_methods::ServingAdmission;
use crate::daemon::machine_settings::file::MachineSettingsFile;
use crate::daemon::process::database::DatabaseFile;
use crate::daemon::process::provider_accounts::ProviderAccountObservation;
use crate::daemon::process::providers::Providers;
use crate::daemon::process::repo_services::RepoServices;
use crate::daemon::process::session_services::SessionServices;
use crate::daemon::process::stop::DaemonStopReason;
use crate::daemon::process::supervision::ProcessStateTracker;
use crate::daemon::process::workspace_services::{WorkspaceWork, WorktreeCleanupRequests};
use crate::data_acts::erase::EraseStep;
use crate::orchestration::session_directory::SessionDirectory;
use crate::orchestration::workflow::WorkflowRuntime;
use crate::plan_verdict::hand_off::PlanHandOff;
use jiff::Timestamp;
use sidekicks_contracts::process_identity::ProcessIdentity;
use sidekicks_contracts::release_manifest::ReleaseVersion;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_ipc::presence::PresenceRegister;
use sidekicks_mcp::client::McpClient;
use sidekicks_mcp::inventory_service::McpInventoryService;
use sidekicks_mcp::mutation::service::McpMutationService;
use sidekicks_mcp::sign_in::service::SignInService;
use sidekicks_mcp::sign_in::sign_out::owed::OwedSignOuts;
use sidekicks_platforms::DaemonRunFolder;
use sidekicks_platforms::Spawner;
use sidekicks_platforms::WallClock;
use sidekicks_policy::authorizer::Authorizer;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_recovery::database_file::copy::DatabaseFileCopier;
use sidekicks_recovery::restart_settle::RestartSettle;
use sidekicks_recovery::startup::StartupRecovery;
use sidekicks_recovery::stop_intent::StopIntentFile;
use sidekicks_session::attention::delivery::digest::EmailDigest;
use sidekicks_session::attention::delivery::web_address::sender::WebAddressSender;
use sidekicks_session::attention::service::AttentionService;
use sidekicks_session::directory::list_feed::SessionListFeed;
use sidekicks_session::plan_holds::PlanHolds;
use sidekicks_session::search::index::live::LiveIndex;
use sidekicks_shell::orphan::guard::OrphanGuard;
use sidekicks_shell::table::ShellTable;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::credential_store::items::SecretItems;
use sidekicks_store::data_folder::lock::DataFolderLock;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::machine::identity_key::MachineIdentity;
use sidekicks_store::machine::local::LocalMachine;
use sidekicks_workspace::clone::service::CloneService;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::worktree::creation::WorktreeCreator;
use sidekicks_workspace::git::worktree::setup::WorktreeSetupRunner;
use sidekicks_workspace::project::list_feed::ProjectListFeed;
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// What the method tables' services are built from: what the start opened, read and built first.
pub(crate) struct MethodInputsStart<'start> {
    /// A private home must not launch the user's desktop or touch its notifications.
    pub(crate) is_isolated: bool,
    /// The open database file.
    pub(crate) database: &'start DatabaseFile,
    /// The repository services; the chats' writes and the askpass broker are taken from them.
    pub(crate) repo: &'start mut RepoServices,
    /// The providers, whose ports the session directory registers on.
    pub(crate) providers: &'start Providers,
    /// The artifact store, whose payloads and publisher the sessions store through.
    pub(crate) artifacts: &'start ArtifactMethods,
    /// This machine.
    pub(crate) machine: LocalMachine,
    /// This machine's device id, which a run's hold on a shell names.
    pub(crate) machine_device_id: DeviceId,
    /// The daemon's one scheduler.
    pub(crate) scheduler: Arc<Scheduler>,
    /// The session search index.
    pub(crate) search_index: Arc<LiveIndex>,
    /// The session directory, the one the session tools and the drivers' hooks read.
    pub(crate) session_directory: Arc<SessionDirectory>,
    /// The daemon's wall clock.
    pub(crate) clock: Arc<dyn WallClock>,
    /// The thread every child starts on.
    pub(crate) spawner: Spawner,
    /// The daemon's git.
    pub(crate) git: GitRunner,
    /// The current login environment.
    pub(crate) base_environment: sidekicks_platforms::LoginEnvironment,
    /// The one bound on shell-line reads.
    pub(crate) shell_lines: Arc<ShellLineReadingBound>,
    /// The current machine settings. Each new decision takes one snapshot.
    pub(crate) live_settings:
        tokio::sync::watch::Receiver<sidekicks_contracts::machine::settings::MachineSettings>,
    /// The approval rules, parsed and checked.
    pub(crate) authorizer: Arc<Authorizer>,
    /// The daemon's secrets.
    pub(crate) secret_items: Arc<SecretItems>,
    /// This machine's two keys, started on their own task.
    pub(crate) machine_identity: Arc<MachineIdentity>,
    /// The machine's settings file.
    pub(crate) settings: Arc<MachineSettingsFile>,
    /// The daemon's configuration.
    pub(crate) configuration: Arc<ConfigurationStore>,
    /// The service's backups.
    pub(crate) backups: Arc<Backups>,
    /// bun's install, which the drivers ask bun's path from.
    pub(crate) bun: Arc<BunInstall>,
    /// The session list's feed, the one the repository services refresh.
    pub(crate) list_feed: Arc<SessionListFeed>,
    /// The plan store's holds, the same the session list reads.
    pub(crate) plan_holds: Arc<dyn PlanHolds>,
    /// The record of every child of the daemon, opened by the start.
    pub(crate) orphan_guard: Arc<OrphanGuard>,
    /// The copy the recovery pass copies the store's files aside with.
    pub(crate) copier: Arc<DatabaseFileCopier>,
    /// The person's home folder.
    pub(crate) home_folder: &'start Path,
    /// The daemon's data folder.
    pub(crate) data_folder: &'start RemovalRoot,
    /// Serializes the durable record written before transferring session ownership.
    pub(crate) move_marker: sidekicks_store::data_folder::transfer::MoveMarker,
    /// The daemon's run folder.
    pub(crate) run_folder: &'start DaemonRunFolder,
    /// The daemon's own program.
    pub(crate) daemon_program: &'start Path,
    /// The daemon's own process as the system knows it.
    pub(crate) process_identity: ProcessIdentity,
    /// The service's own release version.
    pub(crate) version: ReleaseVersion,
    /// When the start began.
    pub(crate) started_at: Timestamp,
    /// Where the daemon is in its own life.
    pub(crate) process_state: Arc<ProcessStateTracker>,
    /// The serving socket's record of mutating calls, set once its gate chain is built.
    pub(crate) in_flight: ServingAdmission,
    /// Starts the daemon's stop for the reason given.
    pub(crate) accept_stop: Arc<dyn Fn(DaemonStopReason) + Send + Sync>,
    /// The intent the person's Stop writes, which the recovery pass reads and a purge drops from.
    pub(crate) stop_intent: Arc<StopIntentFile>,
    /// The erase's step that ends the daemon's work as the stop does.
    pub(crate) stop_work: EraseStep<DataFolderLock>,
    /// The erase's step that closes everything that holds a file in the data folder.
    pub(crate) close_data_folder: EraseStep,
    /// The daemon's stop, which refuses every provider start once begun.
    pub(crate) work_stop: CancellationToken,
}

/// What the start runs next and the stop ends, of what it built for the method tables.
pub(crate) struct MethodInputs {
    /// The same undo service and run locks as the recovery controls.
    pub(crate) run_recovery: crate::ipc::handlers::run::recovery::RunRecovery,
    /// Held until shutdown to drain grants and any credential cleanup they start.
    pub(crate) hosted_account: Arc<crate::hosted_account::HostedSignIn>,
    /// Owns only the current machine's Remote Control permission and connections.
    pub(crate) remote_control: Arc<crate::remote::lifecycle::RemoteControl>,
    /// Binds new sessions to a requested working tree.
    pub(crate) folders: Arc<sidekicks_session::working_folder::SessionWorkingFolders>,
    /// Shared with run controls and recovery.
    pub(crate) session_messages: Arc<crate::orchestration::session_messages::SessionMessageService>,
    /// The same hosted readers that serve Review and verify restored message grants.
    pub(crate) request_actions: Arc<crate::ipc::handlers::repo::actions::Actions>,
    /// The worktree retirement service shared with manual cleanup.
    pub(crate) request_cleanup: WorktreeCleanupRequests,
    /// The project groups shared with the tool host.
    pub(crate) groups: Arc<sidekicks_session::groups::service::SessionGroupService>,
    /// The session creator and copy service shared with the tool host.
    pub(crate) forks: Arc<sidekicks_session::create::fork::SessionForks>,
    /// Serves the preview and its session's approved browser tools.
    pub(crate) browser: Arc<crate::agent_tools::browser::SessionBrowser>,
    /// Reconciles interrupted applications and resumes pending task lists after recovery.
    pub(crate) cloud: Arc<crate::ipc::handlers::cloud::CloudMethods>,
    /// Restores immediate switches once recovery has settled the runs.
    pub(crate) switches: Arc<crate::orchestration::provider_switch::ProviderSwitches>,
    /// Follows raised limits whose release was interrupted by shutdown.
    pub(crate) limits: Arc<crate::orchestration::budget_accountant::limits::LimitChanges>,
    /// The session services.
    pub(crate) session: SessionServices,
    /// The engine that takes workflow runs back after queue recovery.
    pub(crate) workflows: WorkflowRuntime,
    /// The recovery pass, run once the socket is bound and before any follow of the log begins.
    pub(crate) recovery: StartupRecovery,
    /// The restart's settle, which the person's Stop drains the live runs through.
    pub(crate) restart_settle: Arc<RestartSettle>,
    /// The live projects list, closed at the stop.
    pub(crate) project_list_feed: Arc<ProjectListFeed>,
    /// The clone service, which owns the askpass broker and closes it at the stop; `None` when it
    /// could not start.
    pub(crate) clones: Option<Arc<CloneService>>,
    /// The setup card of every worktree made, whose running commands the stop ends.
    pub(crate) worktree_setup: Arc<WorktreeSetupRunner>,
    /// Makes worktrees and answers the new-worktree form's suggestion.
    pub(crate) worktree_creator: Arc<WorktreeCreator>,
    /// Every session's shells, whose holds a connection's end releases.
    pub(crate) shells: Arc<ShellTable>,
    /// The devices' heartbeats, which the presence methods answer from and each closing
    /// connection drops its own from.
    pub(crate) presence: Arc<PresenceRegister>,
    /// The attention service, started right after the recovery pass.
    pub(crate) attention: Arc<AttentionService>,
    /// The web address's sender, started right after the attention service.
    pub(crate) web_address_sender: Arc<WebAddressSender>,
    /// Sends scheduled and test emails.
    pub(crate) email_digest: Arc<EmailDigest>,
    /// The workspace services' work, which the start begins once the recovery pass has ended.
    pub(crate) workspace_work: WorkspaceWork,
    /// The plan's hand-off, which the create reaches only through a weak handle, so it is held
    /// for the daemon's life.
    pub(crate) plan_hand_off: Arc<PlanHandOff>,
    /// The MCP server inventory, whose fills of the attribution table the start begins.
    pub(crate) mcp_inventory: Arc<McpInventoryService>,
    /// The MCP binding edits' service, whose pass over the edits a stop left unfinished the start
    /// requests.
    pub(crate) mcp_mutations: Arc<McpMutationService>,
    /// The MCP server sign-ins, whose open attempts the stop closes.
    pub(crate) mcp_sign_ins: Arc<SignInService>,
    /// The sign-outs the MCP bindings' removals owe, which the start settles.
    pub(crate) mcp_owed_sign_outs: Arc<OwedSignOuts>,
    /// The provider accounts' background observer, started once the recovery pass has run.
    pub(crate) provider_accounts: ProviderAccountObservation,
    /// The daemon's one client of the sessions' tool servers, which the stop stops.
    pub(crate) mcp_client: Arc<McpClient>,
    /// The dispatch used by workflow steps, agent calls and restart recovery.
    pub(crate) mcp_dispatch: Arc<sidekicks_mcp::client::dispatch::McpToolDispatch>,
    /// The session tools every spawn offers, which the tool server's registration fixes.
    pub(crate) offered_session_tools: OfferedSessionTools,
}
