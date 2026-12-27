//! Starts the shared skill registry and its pack contributor before any session resumes.

use std::path::Path;
use std::sync::Arc;

use sidekicks_agent::skill::pack::register_skill_packs;
use sidekicks_agent::skill::{SkillLibrary, SkillLibraryStart};
use sidekicks_store::data_folder::data_folder;
use sidekicks_workflow::engine::WorkflowEngine;
use sidekicks_workspace::project::records::ProjectRecords;
use tokio_util::sync::CancellationToken;

use super::error::MethodInputsError;
use crate::daemon::process::database::DatabaseFile;
use crate::daemon::process::provider_accounts::ProviderAccountPlane;
use crate::daemon::process::providers::Providers;
use crate::daemon::process::repo_services::RepoServices;
use crate::ipc::handlers::agent::definition::DefinitionMethods;

/// Opens the records and joins the shared project watch before registering the provider port.
#[expect(
    clippy::too_many_arguments,
    reason = "The registries share the daemon services."
)]
pub(super) async fn start(
    spawner: sidekicks_platforms::Spawner,
    settings: Arc<dyn sidekicks_workspace::machine_settings::MachineSettingsReader>,
    database: &DatabaseFile,
    providers: &Providers,
    projects: Arc<ProjectRecords>,
    repo: &RepoServices,
    accounts: &ProviderAccountPlane,
    home: &Path,
    stop: CancellationToken,
) -> Result<Arc<SkillLibrary>, MethodInputsError> {
    let skills = SkillLibrary::start(SkillLibraryStart {
        spawner,
        settings,
        home: home.to_owned(),
        providers: Arc::clone(&providers.registry),
        reads: Arc::clone(&database.pool),
        writer: Arc::clone(&database.writer),
        projects,
        folders: Arc::clone(&repo.folder_watch),
        attachments: repo.mounts.attach_notice().subscribe(),
        accounts: accounts.observation.account_notices(),
        plugins: sidekicks_agent::plugin::PluginLibrary::start(
            Arc::clone(&providers.registry),
            Arc::clone(&accounts.registry),
            accounts.observation.account_notices(),
            stop.clone(),
        )
        .await
        .map_err(MethodInputsError::Skills)?,
        stop: stop.clone(),
    })
    .await
    .map_err(MethodInputsError::Skills)?;
    register_skill_packs(
        &skills,
        &providers.ports,
        Arc::clone(&database.pool),
        data_folder(home),
        stop,
    );
    Ok(skills)
}

/// Open saved agents on the same home and project watch, with both sources of usage changes.
pub(super) async fn definitions(
    skills: &Arc<SkillLibrary>,
    database: &DatabaseFile,
    workflows: &WorkflowEngine,
    data_folder: &Path,
    work_stop: CancellationToken,
) -> Result<DefinitionMethods, MethodInputsError> {
    Ok(DefinitionMethods {
        registry: sidekicks_agent::definition::registry::DefinitionRegistry::start(
            Arc::clone(skills),
            Arc::clone(&database.pool),
            Arc::clone(&database.writer),
            data_folder.to_path_buf(),
            work_stop,
        )
        .await
        .map_err(MethodInputsError::Definitions)?,
        reads: Arc::clone(&database.pool),
        kinds: workflows.kinds().kinds,
        workflow_changes: workflows.watch_definition_changes(),
        followers: Arc::clone(&database.followers),
    })
}
