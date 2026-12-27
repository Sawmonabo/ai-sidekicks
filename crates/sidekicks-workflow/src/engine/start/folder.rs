//! The folder a run works in: a project session's run bound to that session's workspace, a named
//! project's run in a workspace of its own, the session's own folder, or a private run folder.
//! A child inherits its caller's checkout or working path.

use std::path::{Path, PathBuf};

use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_store::data_folder::workflow_run_folder;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_workspace::run_setup_gates::execution_root::context::RunContextBinding;

use super::{CheckedStart, WorkflowRunStart, WorkflowRunStartError, WorkflowRunStarter};

/// Only a private folder created by this start is removed if the start fails.
pub(super) enum RunFolder {
    Session(PathBuf),
    Own(StoredTree),
}

/// What a start prepared once its checks passed: the run's id, its start, its folder and, for a
/// project session's run, its binding in that session's workspace, or for a named project's run,
/// in its own.
pub(super) struct PreparedStart {
    /// The run.
    pub(super) workflow_run_id: WorkflowRunId,
    /// Its start.
    pub(super) started_at: WireInstant,
    /// The folder it works in.
    pub(super) folder: RunFolder,
    /// Its binding in a workspace, where it works in a project's repository.
    pub(super) binding: Option<RunContextBinding>,
    /// The managed mount held by this chat, independent of later conversion.
    pub(super) chat_mount_id: Option<RepoMountId>,
    /// Still needed unless a new session worktree was reserved for this start.
    pub(super) cancel_before_queue: Option<AppendCancellation>,
}

impl RunFolder {
    pub(super) fn path(&self) -> &Path {
        match self {
            Self::Session(path) => path,
            Self::Own(tree) => tree.path(),
        }
    }
}

impl WorkflowRunStarter {
    // Takes the run's start, binds a project session's run to that session's workspace and a named
    // project's run in a workspace of its own, whose root the run works in, and makes the run's
    // own folder where neither binds and the session has none.
    pub(super) async fn prepare(
        &self,
        start: &WorkflowRunStart,
        workflow_run_id: WorkflowRunId,
        checked: &CheckedStart,
        mut cancel_before_queue: Option<AppendCancellation>,
    ) -> Result<PreparedStart, WorkflowRunStartError> {
        let started_at = WireInstant::now();
        let session_id = start.session_id;
        let binding = if let Some(call) = &start.parent_step
            && let Some(workspace) = call.session_workspace
        {
            Some(
                self.binder
                    .bind_child_run(
                        session_id,
                        workflow_run_id,
                        call.step.workflow_run_id,
                        workspace,
                    )
                    .await
                    .map_err(WorkflowRunStartError::Binding)?,
            )
        } else {
            match (&checked.project_root, checked.session.shape) {
                (Some(root), _) => Some(
                    self.binder
                        .bind_project_run(session_id, workflow_run_id, root)
                        .await
                        .map_err(WorkflowRunStartError::Binding)?,
                ),
                // The workflow's name stands for a chat's first message in a new tree's name.
                (None, SessionShape::Project) => Some(
                    self.binder
                        .bind_session_run(
                            session_id,
                            workflow_run_id.text().as_str(),
                            checked.workflow_name.as_str(),
                            &mut cancel_before_queue,
                        )
                        .await
                        .map_err(|error| WorkflowRunStartError::session_binding(error, start))?,
                ),
                (None, SessionShape::Chat) => None,
            }
        };
        let mut chat_mount_id = None;
        let folder = if let Some(binding) = &binding {
            RunFolder::Session(binding.execution_root().to_path_buf())
        } else if let Some(folder) = &checked.session.working_folder {
            chat_mount_id = match &start.parent_step {
                Some(call) => call.chat_mount_id,
                None => Some(
                    checked
                        .session
                        .repository
                        .as_ref()
                        .filter(|repository| !repository.is_project())
                        .ok_or_else(super::check::placement_changed)?
                        .repo_mount_id,
                ),
            };
            RunFolder::Session(folder.clone())
        } else {
            let folder = workflow_run_folder(
                self.data_folder.path(),
                &checked.definition_id,
                &workflow_run_id,
            );
            let selected = self
                .data_folder
                .create_run(folder)
                .await
                .map_err(WorkflowRunStartError::Folder)?;
            RunFolder::Own(selected)
        };
        Ok(PreparedStart {
            workflow_run_id,
            started_at,
            folder,
            binding,
            chat_mount_id,
            cancel_before_queue,
        })
    }
}
