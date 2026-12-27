//! Session and agent starts read the current account, place and settings together. A relaunch
//! uses the newly selected account in the session's original distribution.

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::driver::agent_run::AgentWorkspace;
use sidekicks_provider::driver::contract::settings::resolve_auto_memory;
use sidekicks_provider::driver::{
    ProviderAccountFolders, SessionSpawnContext, SessionSpawnContextResolver,
};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_workspace::git::diff::branch::review_base;
use sidekicks_workspace::working_folder::read_working_folder;
use sidekicks_workspace::wsl::distribution_place;

use super::{RunFolder, SessionDirectoryProviderPort, SessionDirectoryProviderPortError};
use crate::console_state::{
    read_session_advisor_model, read_session_auto_memory, read_session_max_steps_per_turn,
};
use crate::run::checkout::read_review_checkout;

impl SessionDirectoryProviderPort {
    // The folders of `provider_account_id`'s account.
    async fn read_account_folders(
        &self,
        provider_account_id: ProviderAccountId,
    ) -> Result<ProviderAccountFolders, SessionDirectoryProviderPortError> {
        self.deps
            .provider_accounts
            .require_port()?
            .resolve_account_folders(provider_account_id)
            .await
            .map_err(SessionDirectoryProviderPortError::AccountFolders)
    }

    async fn resolve_spawn_context_of(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        agent_folder: Option<(PathBuf, Option<PathBuf>)>,
        workspace: Option<Arc<AgentWorkspace>>,
    ) -> Result<SessionSpawnContext, SessionDirectoryProviderPortError> {
        let account = provider_account_id.clone();
        let selected = workspace.clone();
        let prepared = agent_folder.as_ref().map(|(folder, _)| folder.clone());
        let (working_folder, project_id, step_bound, advisor_model, auto_memory, provider) = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let folder = read_working_folder(reader, &session_id)?;
                // A workflow's checkout can be unrelated to its parent chat. Require the
                // same active mount and prepared root before using its project notes.
                let project_id = if let Some(workspace) = selected {
                    match &workspace.project {
                        Some(root)
                            if prepared.is_some() && workspace.working_folder == prepared =>
                        {
                            sidekicks_workspace::project::records::read_project_root_on(
                                reader,
                                &root.project_id,
                            )?
                            .filter(|current| current == root)
                            .map(|current| current.project_id)
                        }
                        _ => None,
                    }
                } else if prepared.is_none() || prepared == folder.working_folder {
                    folder.repository.as_ref().and_then(|repo| repo.project_id)
                } else {
                    None
                };
                Ok::<_, SessionDirectoryProviderPortError>((
                    folder,
                    project_id,
                    read_session_max_steps_per_turn(reader, &session_id)?,
                    read_session_advisor_model(reader, &session_id)?,
                    read_session_auto_memory(reader, &session_id)?,
                    query_registered_account(reader, &account)?.map(|account| account.provider),
                ))
            })
            .await?;
        let place = workspace
            .as_ref()
            .map_or(&working_folder.place, |workspace| &workspace.place);
        let distribution = distribution_place(place.as_ref()).cloned();
        let checkout_place = place.clone();
        let (folder, settings, project_rows, account_folders) = tokio::try_join!(
            async {
                if let Some(agent_folder) = agent_folder {
                    return Ok::<_, SessionDirectoryProviderPortError>(agent_folder);
                }
                let (Some(path), Some(repository)) =
                    (working_folder.working_folder, working_folder.repository)
                else {
                    return Err(SessionDirectoryProviderPortError::NoWorkingFolder { session_id });
                };
                let folder = RunFolder {
                    workspace_id: repository.workspace_id,
                    repo_mount_id: repository.repo_mount_id,
                    place: working_folder.place,
                    vcs_type: repository.vcs_type,
                    path,
                };
                let common = self.read_common_folder(&folder).await?;
                Ok((folder.path, common))
            },
            self.read_settings(),
            async {
                if let Some(workspace) = workspace {
                    return Ok(workspace.project_rows.clone());
                }
                self.deps
                    .project_records
                    .read_environment_rows_of_session(session_id)
                    .await
                    .map_err(SessionDirectoryProviderPortError::from)
            },
            self.read_account_folders(provider_account_id.clone()),
        )?;
        let guest = if let Some(place) = distribution {
            let home = self
                .deps
                .homes
                .prepare(&settings.provider_command_paths, place, provider_account_id)
                .await
                .map_err(SessionDirectoryProviderPortError::AccountFolders)?;
            Some(Arc::new(home))
        } else {
            None
        };
        let git_hook = if project_id.is_some() && folder.1.is_some() {
            Some(self.deps.git.agent_hook(checkout_place.as_ref()).await?)
        } else {
            None
        };
        Ok(SessionSpawnContext {
            git_hook,
            project_id,
            guest,
            working_directory: folder.0,
            git_common_folder: folder.1,
            every_project_rows: settings.environment_rows,
            dictation_language: settings
                .voice
                .dictation_language
                .map(sidekicks_contracts::wire::text::FreeFormText::into_string),
            project_rows,
            account_folders,
            step_bound,
            advisor_model,
            auto_memory: provider.as_ref().map_or(auto_memory, |provider| {
                resolve_auto_memory(auto_memory, &settings.provider_settings, provider)
            }),
        })
    }
}

impl SessionSpawnContextResolver for SessionDirectoryProviderPort {
    /// Resolves the session's working folder, settings and account in its own place.
    /// Fails if the workspace, account, settings or distribution cannot be reached.
    fn resolve_spawn_context(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<SessionSpawnContext, Box<dyn Error + Send + Sync>>> {
        async move {
            self.resolve_spawn_context_of(session_id, provider_account_id, None, None)
                .await
                .map_err(Into::into)
        }
        .boxed()
    }

    /// Resolves the agent's folder and environment while retaining the session's account.
    /// Fails if the workspace, account, settings or distribution cannot be reached.
    fn resolve_agent_spawn_context(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        working_folder: PathBuf,
        git_common_folder: Option<PathBuf>,
        workspace: Option<Arc<AgentWorkspace>>,
    ) -> BoxFuture<'_, Result<SessionSpawnContext, Box<dyn Error + Send + Sync>>> {
        async move {
            self.resolve_spawn_context_of(
                session_id,
                provider_account_id,
                Some((working_folder, git_common_folder)),
                workspace,
            )
            .await
            .map_err(Into::into)
        }
        .boxed()
    }

    /// The session's newest live workspace's prepared root, else the folder it was bound to, else
    /// the checkout that holds it; `None` for a session with no live workspace naming one. Fails
    /// as the read fails.
    fn resolve_run_folder(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<Option<PathBuf>, Box<dyn Error + Send + Sync>>> {
        async move {
            let read = self.read_run_folder(session_id, None).await?;
            Ok::<_, Box<dyn Error + Send + Sync>>(read.map(|folder| folder.path))
        }
        .boxed()
    }

    fn resolve_review_base(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> BoxFuture<'_, Result<GitObjectId, Box<dyn Error + Send + Sync>>> {
        async move {
            let (checkout, base) = self
                .deps
                .pool
                .read(ReadLength::Short, move |reader| {
                    read_review_checkout(reader, session_id, run_id)?
                        .ok_or(SessionDirectoryProviderPortError::NoWorkingFolder { session_id })
                })
                .await?;
            let git = &self.deps.git;
            let place = checkout.place.as_ref();
            checkout.source.verify_bound(git, place).await?;
            let commit = review_base(git, place, &checkout.source.checkout_root, base).await?;
            checkout.source.verify_bound(git, place).await?;
            Ok(commit)
        }
        .boxed()
    }
}
