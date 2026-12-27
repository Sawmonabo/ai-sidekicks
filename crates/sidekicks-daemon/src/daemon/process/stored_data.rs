//! The method inputs that act on the daemon's stored data as a whole: the one session purge that
//! `Delete old data` and a damaged session's `Delete session` share, the repack a purge schedules,
//! damaged history, and the flush a quit sends, which reaches the serving socket's record of
//! mutating calls.

use std::sync::Arc;

use sidekicks_artifact::payload_store::PayloadStore;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_mcp::client::McpClient;
use sidekicks_platforms::volume_free_bytes;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::run::posture::ExecutionPostureService;
use sidekicks_recovery::damaged_history::{DamagedHistory, DamagedHistoryDeps, SessionDeletePurge};
use sidekicks_recovery::projection_rebuild::ProjectionRebuildService;
use sidekicks_recovery::restart_settle::RestartSettle;
use sidekicks_recovery::stop_intent::StopIntentFile;
use sidekicks_session::conversations::purge::ConversationPurge;
use sidekicks_shell::table::ShellTable;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::database::writer::repack::RepackJobDeps;
use sidekicks_workspace::project::list_feed::ProjectListFeed;

use crate::daemon::backup::run::{BACKUP_BUDGET, Backups};
use crate::daemon::configuration::ConfigurationStore;
use crate::daemon::lifecycle_methods::{LifecycleMethodsDeps, ServingAdmission, flush_writes};
use crate::daemon::process::database::DatabaseFile;
use crate::daemon::process::repo_services::RepoServices;
use crate::daemon::process::session_services::SessionServices;
use crate::daemon::process::stop::DaemonStopReason;
use crate::daemon::retention_methods::RetentionMethodsDeps;
use crate::data_acts::purge::{SessionPurge, SessionPurgeDeps};

/// What the stored data's methods are built from: the services the start has built, and the two
/// recovery services the start's recovery pass shares with damaged history.
pub(crate) struct StoredDataMethodsStart<'start> {
    /// The page owner retires a session's active downloads and held saves during purge.
    pub(crate) preview: std::sync::Weak<
        sidekicks_browser::host::Browser<crate::ipc::local_gateway::page_host::PageHostRole>,
    >,
    /// Settles undelivered messages before a purge removes their source events.
    pub(crate) messages: Arc<crate::orchestration::session_messages::SessionMessageService>,
    /// The open database file.
    pub(crate) database: &'start DatabaseFile,
    /// The repository services, whose managed workspaces a purge deletes and whose capture
    /// packing forgets a purged session's capture folders.
    pub(crate) repo: &'start RepoServices,
    /// The service's data folder, whose session storage folders a purge deletes.
    pub(crate) data_folder: &'start RemovalRoot,
    /// The session services.
    pub(crate) session_services: &'start SessionServices,
    /// The artifact store's payloads, which a purge unlinks once no manifest names them.
    pub(crate) payloads: Arc<PayloadStore>,
    /// The terminals' shells, which a purge ends.
    pub(crate) shells: Arc<ShellTable>,
    /// The tool-server client, whose connections of a purged session a purge closes.
    pub(crate) mcp_client: Arc<McpClient>,
    /// The project list, which a purge tells of each session it marks and removes.
    pub(crate) project_list_feed: Arc<ProjectListFeed>,
    /// Every driver, through which a purge deletes the provider's copy of each conversation.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// The runs' postures, which forget what they kept for a purged session.
    pub(crate) execution_postures: Arc<ExecutionPostureService>,
    /// This machine, named in each purge's receipt.
    pub(crate) machine_id: MachineId,
    /// The configuration store holding the retention bounds.
    pub(crate) configuration: Arc<ConfigurationStore>,
    /// The daemon's one scheduler, which runs the repack a purge schedules.
    pub(crate) scheduler: Arc<Scheduler>,
    /// The service's backups, one of which follows a purge that removed a session.
    pub(crate) backups: Arc<Backups>,
    /// The rebuilds of a session's projections, shared with the start's recovery pass.
    pub(crate) projection_rebuild: Arc<ProjectionRebuildService>,
    /// What a restart left in a session, settled; shared with the start's recovery pass.
    pub(crate) restart_settle: Arc<RestartSettle>,
    /// The intent the person's Stop left; shared with the start's recovery pass.
    pub(crate) stop_intent: Arc<StopIntentFile>,
    /// The serving socket's record of mutating calls, set once its gate chain is built.
    pub(crate) in_flight: ServingAdmission,
    /// Starts the daemon's stop for the reason given.
    pub(crate) accept_stop: Arc<dyn Fn(DaemonStopReason) + Send + Sync>,
}

/// The inputs of the retention, lifecycle and damaged-history methods.
pub(crate) struct StoredDataMethods {
    /// The retention methods' inputs.
    pub(crate) retention: RetentionMethodsDeps,
    /// The lifecycle verbs' inputs.
    pub(crate) lifecycle: LifecycleMethodsDeps,
    /// The sessions whose history is damaged, and their two recovery actions.
    pub(crate) damaged_history: Arc<DamagedHistory>,
}

/// Builds the one session purge over `start`'s services, then the retention methods' and damaged
/// history's inputs over it and the lifecycle verbs' flush over the database's writer.
pub(crate) fn build_stored_data_methods(start: StoredDataMethodsStart<'_>) -> StoredDataMethods {
    let StoredDataMethodsStart {
        messages,
        preview,
        database,
        repo,
        data_folder,
        session_services,
        payloads,
        shells,
        mcp_client,
        project_list_feed,
        providers,
        execution_postures,
        machine_id,
        configuration,
        scheduler,
        backups,
        projection_rebuild,
        restart_settle,
        stop_intent,
        in_flight,
        accept_stop,
    } = start;
    let purge = Arc::new(SessionPurge::new(SessionPurgeDeps {
        messages: Arc::downgrade(&messages),
        preview,
        writer: Arc::clone(&database.writer),
        reads: Arc::clone(&database.pool),
        event_log: Arc::clone(&database.event_log),
        machine_id,
        transition_lock: Arc::clone(session_services.changes.transition_lock()),
        changes: Arc::clone(&session_services.changes),
        shells,
        mcp_client,
        conversations: Arc::new(ConversationPurge::new(
            Arc::clone(&database.pool),
            providers,
        )),
        managed_workspaces: Arc::clone(&repo.workspaces),
        data_folder: data_folder.clone(),
        packing: Arc::clone(&repo.packing),
        command_windows: Arc::clone(&session_services.command_windows),
        project_rules: Arc::clone(&session_services.approvals.rules),
        list_feed: Arc::clone(&session_services.list_feed),
        project_list_feed,
        ranking: Arc::clone(&session_services.related_ranking),
        payloads,
        truncation: Arc::clone(&database.truncation),
        recovery: Arc::clone(&database.status),
        sessions: Arc::clone(&session_services.sessions),
        open_sessions: Arc::clone(&session_services.open_sessions),
        execution_postures,
        questions: Arc::clone(&session_services.questions),
        stop_intent: Arc::clone(&stop_intent),
    }));
    let damaged_history = Arc::new(DamagedHistory::new(DamagedHistoryDeps {
        reads: Arc::clone(&database.pool),
        session_events: Arc::clone(&session_services.sessions),
        appender: Arc::clone(&session_services.appender),
        writer: Arc::clone(&database.writer),
        projection_rebuild,
        restart_settle,
        run_engine: Arc::clone(&session_services.engine),
        purge: Arc::clone(&purge) as Arc<dyn SessionDeletePurge>,
        status: Arc::clone(&database.status),
        stop_intent,
    }));
    StoredDataMethods {
        retention: RetentionMethodsDeps {
            configuration,
            reads: Arc::clone(&database.pool),
            purge,
            scheduler,
            repack: Arc::new(RepackJobDeps::new(
                Arc::clone(&database.writer),
                Arc::clone(&database.truncation),
                database.database_path.clone(),
                volume_free_bytes,
                database.live_runs.clone(),
                BACKUP_BUDGET,
            )),
            backups,
        },
        lifecycle: LifecycleMethodsDeps {
            flush: flush_writes(in_flight, Arc::clone(&database.writer)),
            accept_stop,
        },
        damaged_history,
    }
}
