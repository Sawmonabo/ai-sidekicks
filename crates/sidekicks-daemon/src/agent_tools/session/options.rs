//! `session_options`' handler: the person's active projects with their branches and groups, each
//! provider with the models and efforts its current account offers, the permission levels and the
//! computers.

use std::collections::{BTreeMap, HashSet};

use super::{SessionToolExecutor, ToolResult, remote::discovery};
use futures::future::{join_all, try_join_all};
use sidekicks_agent::tools::session::options::{
    ModelOptions, ProjectOptions, ProviderOptions, SessionOptions,
};
use sidekicks_contracts::project::ProjectState;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::peer::discovery::SessionPeerOptionsResponse;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::machine::local::read_local_machine;
use sidekicks_workspace::schema::MountOrigin;
use strum::VariantArray as _;

use crate::agent_tools::AgentToolError;

// One active project's name, the folder the person attached for it and its groups' names.
struct ProjectRow {
    name: String,
    mount_id: Option<String>,
    groups: Vec<String>,
}

/// `session_options`: everything a new session can be started with, as its contract prints it.
/// Project, branch or machine read failures stop the call. Catalog failures stay
/// with their provider so the other options remain usable.
pub(crate) async fn list_session_options(
    executor: &SessionToolExecutor,
    call: &CallbackToolInvocation,
    row: Option<&mut sidekicks_contracts::session::tool::SessionToolUpdatedPayload>,
) -> ToolResult {
    let machine = read_local_machine(&executor.pool)
        .await
        .map_err(AgentToolError::failed)?;
    let local = local_options(executor, machine.map(|machine| machine.name)).await?;
    let (words, count) = discovery::all_options(executor, call, local).await?;
    if let Some(row) = row {
        row.result = Some(if count == 1 {
            "1 option".into()
        } else {
            format!("{count} options")
        });
        row.body = Some(words.clone());
    }
    Ok(words)
}

/// A receiving computer returns its own options only. The source supplies its verified name.
pub(super) async fn local_options(
    executor: &SessionToolExecutor,
    computer: Option<String>,
) -> ToolResult<SessionPeerOptionsResponse> {
    let branches = &executor.branches;
    let providers = &executor.providers;
    let creation = &executor.actions.forks.creation;
    let project_rows = read_project_rows(&executor.pool).await?;
    let projects = try_join_all(project_rows.into_iter().map(|project| async move {
        let branch_names = match &project.mount_id {
            None => Vec::new(),
            Some(mount_id) => {
                let mount_id = RepoMountId::new(mount_id).map_err(AgentToolError::failed)?;
                branches
                    .read(&mount_id)
                    .await
                    .map_err(AgentToolError::failed)?
                    .branches
                    .into_iter()
                    .map(|branch| branch.name.as_str().to_owned())
                    .collect()
            }
        };
        Ok::<_, AgentToolError>(ProjectOptions {
            name: project.name,
            branches: branch_names,
            groups: project.groups,
        })
    }))
    .await?;
    let provider_options = join_all(providers.drivers().map(|(provider, _)| async move {
        let name = providers
            .descriptor(provider)
            .expect("each listed driver is registered")
            .name;
        let models = match creation.draft_models(provider).await {
            Ok(models) => {
                // The tool names a provider ID, with no separate window choice.
                // Prefer the ordinary row even when the large window was listed first.
                let mut seen = HashSet::new();
                Ok(models
                    .iter()
                    .filter(|model| !model.larger_window)
                    .chain(models.iter().filter(|model| model.larger_window))
                    .filter(|model| seen.insert(model.native_id().as_str()))
                    .map(|model| ModelOptions {
                        id: model.native_id().as_str().to_owned(),
                        efforts: model
                            .effort_levels
                            .as_deref()
                            .unwrap_or_default()
                            .iter()
                            .map(|level| level.as_str().to_owned())
                            .collect(),
                    })
                    .collect())
            }
            Err(error) => Err(match super::tool_error(error) {
                AgentToolError::Denied(reason) | AgentToolError::Refused(reason) => reason,
                AgentToolError::Failed(error) => {
                    tracing::warn!(
                        %provider,
                        error = &*error as &(dyn std::error::Error + 'static),
                        "could not list models for a new session"
                    );
                    "The model list could not be read.".to_owned()
                }
            }),
        };
        ProviderOptions {
            name: name.to_owned(),
            models,
        }
    }))
    .await;
    let options = SessionOptions {
        projects,
        providers: provider_options,
        permission_level_names: PermissionLevel::VARIANTS,
        computers: computer.into_iter().collect(),
    };
    let count = options.projects.len()
        + options
            .providers
            .iter()
            .filter(|provider| provider.models.is_ok())
            .count()
        + options.computers.len();
    Ok(SessionPeerOptionsResponse {
        count: SafeInt::from_usize(count),
        words: options.to_string(),
    })
}

// The active projects by name, each with its attached folder and its groups, in one read.
async fn read_project_rows(pool: &DatabaseReadPool) -> Result<Vec<ProjectRow>, AgentToolError> {
    let active = <&'static str>::from(ProjectState::Active);
    let attached = <&'static str>::from(MountOrigin::Attached);
    let sql = format!(
        "SELECT project.name, project.id,
                (SELECT mount.id FROM repo_mounts AS mount
                  WHERE mount.project_id = project.id AND mount.origin = '{attached}'
                  ORDER BY mount.rowid LIMIT 1),
                session_group.name
           FROM projects AS project
           LEFT JOIN session_groups AS session_group ON session_group.project_id = project.id
          WHERE project.state = '{active}'
          ORDER BY project.name, project.id, session_group.name"
    );
    pool.read(ReadLength::Short, move |reader| {
        // Keyed by name then id, so two projects of one name stay two.
        let mut projects: BTreeMap<(String, String), (Option<String>, Vec<String>)> =
            BTreeMap::new();
        let mut statement = reader.prepare(&sql)?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        for row in rows {
            let (name, id, mount_id, group) = row?;
            let (_, groups) = projects
                .entry((name, id))
                .or_insert_with(|| (mount_id, Vec::new()));
            groups.extend(group);
        }
        Ok::<_, AgentToolError>(
            projects
                .into_iter()
                .map(|((name, _), (mount_id, groups))| ProjectRow {
                    name,
                    mount_id,
                    groups,
                })
                .collect(),
        )
    })
    .await
}
