//! The method inputs that cloud submissions, task lists and bring-backs share.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use sidekicks_ipc::registry::{MethodRegistryBuilder, RegistrationError};
use sidekicks_provider::cloud::store::CloudStore;
use sidekicks_provider::cloud::terminal::CloudTerminal;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_queue::provider_session::account_starts::SessionAccountStarts;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::followers::SessionEventFollowers;
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use sidekicks_terminal::CommandLine;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::turn_snapshot::folder_work::OwnerFolderWork;
use sidekicks_workspace::git::worktree::creation::WorktreeCreator;
use tokio_util::sync::CancellationToken;

use super::MethodInputsStart;
use crate::daemon::process::session_services::SessionServices;
use crate::daemon::process::shell_table::{ShellTableStartError, shell_mode};
use crate::daemon::process::workspace_services::WorkspaceServices;
use crate::ipc::handlers::cloud::bring_back::BringBack;
use crate::ipc::handlers::cloud::poll::CloudPoller;
use crate::ipc::handlers::cloud::{CloudMethods, register_cloud};
use crate::ipc::handlers::session::import::SessionImports;

/// Shared inputs held until the sessions and worktrees are ready.
pub(super) struct CloudStart {
    store: CloudStore,
    writer: Arc<DatabaseWriter>,
    read_bound: Arc<DamagedFromSequenceReader>,
    followers: Arc<SessionEventFollowers>,
    providers: Arc<ProviderRegistry>,
    installations: tokio::sync::watch::Receiver<()>,
    shell_start: CommandLine,
    scheduler: Arc<Scheduler>,
    stop: CancellationToken,
    git: GitRunner,
    data_folder: RemovalRoot,
    checkout_lock: Arc<KeyedLock<PathBuf>>,
    folder_work: OwnerFolderWork,
}

impl CloudStart {
    /// Takes the daemon's existing handles. Fails if the terminal cannot name this daemon.
    pub(super) fn new(start: &MethodInputsStart<'_>) -> Result<Self, ShellTableStartError> {
        Ok(Self {
            store: CloudStore {
                reads: Arc::clone(&start.database.pool),
            },
            writer: Arc::clone(&start.database.writer),
            read_bound: Arc::clone(&start.database.read_damaged_from_sequence),
            followers: Arc::clone(&start.database.followers),
            providers: Arc::clone(&start.providers.registry),
            installations: start.providers.ports.installation_changes.subscribe(),
            shell_start: shell_mode(start.daemon_program.to_path_buf())?,
            scheduler: Arc::clone(&start.scheduler),
            stop: start.work_stop.clone(),
            git: start.git.clone(),
            data_folder: start.data_folder.clone(),
            checkout_lock: Arc::clone(&start.repo.checkout_lock),
            folder_work: start.repo.packing.folder_work().clone(),
        })
    }

    /// Registers the cloud methods and keeps them for startup after projection recovery.
    pub(super) fn register(
        self,
        builder: &mut MethodRegistryBuilder,
        session: &SessionServices,
        workspace: &WorkspaceServices,
        creator: &Arc<WorktreeCreator>,
        imports: &Arc<SessionImports>,
        starts: &Arc<dyn SessionAccountStarts>,
    ) -> Result<Arc<CloudMethods>, RegistrationError> {
        let poller = CloudPoller::new(
            self.store,
            Arc::clone(&session.appender),
            self.providers,
            self.installations,
            self.scheduler,
            self.stop,
        );
        let methods = Arc::new(CloudMethods {
            poller,
            recovery_cutoff: OnceLock::new(),
            writer: self.writer,
            read_bound: self.read_bound,
            starts: Arc::clone(starts),
            followers: self.followers,
            terminal: CloudTerminal {
                terminals: Arc::clone(&session.terminals),
                shell_start: self.shell_start,
            },
            bring_back: BringBack {
                git: self.git,
                data_folder: self.data_folder,
                checkout_lock: self.checkout_lock,
                folder_work: self.folder_work,
                transition_lock: Arc::clone(session.changes.transition_lock()),
                creator: Arc::clone(creator),
                removal: Arc::clone(&workspace.worktree_methods.removal),
                imports: Arc::clone(imports),
            },
        });
        register_cloud(builder, Arc::clone(&methods))?;
        Ok(methods)
    }
}
