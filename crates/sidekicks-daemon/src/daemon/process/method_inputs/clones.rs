//! The clone service's start over the askpass broker the repository services opened, or why every
//! clone is refused.

use std::error::Error;
use std::path::Path;
use std::sync::Arc;

use sidekicks_std::error_description::describe_error;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::clone::service::{CloneAttachedListener, CloneService, CloneServiceDeps};
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::machine_settings::MachineSettingsReader;
use sidekicks_workspace::project::records::ProjectRecords;
use sidekicks_workspace::project::service::ProjectService;

use crate::daemon::process::repo_services::RepoServices;

/// What the clone service starts from; the start lends its handles and gives the git runner.
pub(super) struct CloneServiceStart<'start> {
    /// The repository services, whose askpass broker the service takes once.
    pub(super) repo: &'start mut RepoServices,
    /// The project writer that keeps a clone's record and attaches the finished clone.
    pub(super) projects: &'start Arc<ProjectService>,
    /// The project records.
    pub(super) records: &'start Arc<ProjectRecords>,
    /// The database's read pool.
    pub(super) reads: &'start Arc<DatabaseReadPool>,
    /// The database's writer.
    pub(super) writer: &'start Arc<DatabaseWriter>,
    /// The machine's settings, which name the folder set for clones.
    pub(super) settings: &'start Arc<dyn MachineSettingsReader>,
    /// The person's home folder, the last place a clone goes.
    pub(super) home_folder: &'start Path,
    /// The daemon's git.
    pub(super) git: GitRunner,
    /// The sessions that waited on a clone, told once it attaches.
    pub(super) clone_attached: Arc<PortRegistration<Arc<dyn CloneAttachedListener>>>,
}

/// Starts the clone service from `start`, answering why every clone is refused where the askpass
/// broker could not open or the service did not start; the start goes on either way.
pub(super) async fn start_clone_service(
    start: CloneServiceStart<'_>,
) -> Result<Arc<CloneService>, String> {
    let askpass = start
        .repo
        .askpass
        .take()
        .expect("the start takes the askpass broker once")?;
    CloneService::start(CloneServiceDeps {
        projects: Arc::clone(start.projects),
        records: Arc::clone(start.records),
        reads: Arc::clone(start.reads),
        writer: Arc::clone(start.writer),
        askpass,
        settings: Arc::clone(start.settings),
        home_folder: start.home_folder.to_path_buf(),
        git: start.git,
        clone_attached: start.clone_attached,
    })
    .await
    .map_err(|error| {
        tracing::warn!(
            error = &error as &(dyn Error + 'static),
            "the clone service did not start, so every clone is refused"
        );
        describe_error(&error)
    })
}
