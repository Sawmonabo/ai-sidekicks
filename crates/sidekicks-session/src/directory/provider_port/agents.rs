//! Native helper definitions shared by a provider start and a session vocabulary read.

use sidekicks_contracts::provider::driver::commands::ProviderCommandBinding;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::session_control::SubagentDefinition;
use sidekicks_provider::driver::session_pack::NativeAgentRead;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_workspace::working_folder::read_working_folder;

/// The same native agents feed provider starts and the session's command vocabulary.
/// A vocabulary read needs no notes. A driver loads them only after resolving the spawn environment.
pub async fn read_spawn_subagent_definitions(
    pool: &DatabaseReadPool,
    providers: &sidekicks_provider::driver::registry::ProviderRegistry,
    session_id: SessionId,
    binding: ProviderCommandBinding,
    purpose: NativeAgentRead,
) -> Result<Vec<SubagentDefinition>, sidekicks_provider::driver::contract::error::DriverError> {
    use sidekicks_provider::driver::contract::error::DriverError;
    let folder = pool
        .read(ReadLength::Short, move |reader| {
            let folder = read_working_folder(reader, &session_id)?.working_folder;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(folder)
        })
        .await
        .map_err(DriverError::Internal)?;
    let packs = providers
        .session_packs
        .require_port()
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    packs
        .native_agents(session_id, binding, folder.unwrap_or_default(), purpose)
        .await
}

impl super::SessionDirectoryProviderPort {
    /// A workflow's tools and process environment use the same mount as its command steps.
    pub(super) async fn opening_project(
        &self,
        session_id: SessionId,
        workflow: Option<sidekicks_contracts::workflow::run::id::WorkflowRunId>,
    ) -> Result<
        (
            Option<sidekicks_workspace::project::records::AttachedProjectRoot>,
            Option<std::sync::Arc<sidekicks_provider::driver::agent_run::AgentWorkspace>>,
        ),
        super::SessionDirectoryProviderPortError,
    > {
        use rusqlite::OptionalExtension as _;
        use sidekicks_contracts::project::ProjectId;
        use sidekicks_contracts::repo::mount::RepoMountId;
        use sidekicks_store::database::stored_column::optional_text_column;
        use sidekicks_workspace::project::records::read_project_root_on;
        use sidekicks_workspace::working_folder::read_mount_environment_rows;
        let Some(workflow) = workflow else {
            return Ok((
                self.deps
                    .project_records
                    .read_project_root_of_session(session_id)
                    .await?,
                None,
            ));
        };
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let project = reader
                    .query_row(
                        "SELECT mount.project_id, mount.id FROM run_execution_contexts context
                 JOIN workspaces workspace ON workspace.id=context.workspace_id
                 JOIN repo_mounts mount ON mount.id=workspace.repo_mount_id
                 WHERE context.run_id=?1 AND context.session_id=?2 AND context.released_at IS NULL",
                        [workflow.text().as_str(), session_id.text().as_str()],
                        |row| {
                            Ok((
                                optional_text_column(row, 0, |value| ProjectId::new(&value))?,
                                sidekicks_store::database::stored_column::text_column(
                                    row,
                                    1,
                                    |value| RepoMountId::new(&value),
                                )?,
                            ))
                        },
                    )
                    .optional()?;
                let root = if let Some((Some(project), mount)) = project {
                    read_project_root_on(reader, &project)?
                        .filter(|root| root.repo_mount_id == mount)
                } else {
                    None
                };
                let folder = super::read_run_folder_on(reader, session_id, Some(workflow))?;
                let (place, project_rows) = if let Some(root) = &root {
                    (
                        root.place.clone(),
                        read_mount_environment_rows(reader, root.repo_mount_id)?,
                    )
                } else if let Some(folder) = &folder {
                    (folder.place.clone(), Vec::new())
                } else {
                    (read_working_folder(reader, &session_id)?.place, Vec::new())
                };
                let workspace = sidekicks_provider::driver::agent_run::AgentWorkspace {
                    working_folder: folder.map(|folder| folder.path),
                    project: root.clone(),
                    place,
                    project_rows,
                };
                Ok::<_, super::SessionDirectoryProviderPortError>((
                    root,
                    Some(std::sync::Arc::new(workspace)),
                ))
            })
            .await
    }
}
