//! A task changes the session's checkout under a file checkpoint. A conversation instead
//! becomes a separate session in a fresh worktree.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::cloud::{
    CloudBringBack, CloudSession, CloudTaskApplyResponse, CloudTaskAttemptRequest,
    CloudTaskCheckpointedPayload, CloudTaskDiffReadResponse, CloudTaskId, CloudTaskReported,
    CloudTaskState, CloudWork,
};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::SnapshotId;
use sidekicks_contracts::transcript::turn_attribution::RUN_START_POSITION;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::worktree::lifecycle::{WorktreeId, WorktreeRetireRequest};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::cloud::ProviderCloudTasks;
use sidekicks_session::checkpoints::copies::{COPIES_LOCK, CopyStore, FileCopyOutcome};
use sidekicks_session::checkpoints::schema::{
    CheckpointVersionContent, CheckpointVersionLeg, CopyMode,
};
use sidekicks_session::checkpoints::store::{
    CheckpointVersion, insert_anchor_checkpoint_statement, insert_version_statement,
};
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};
use sidekicks_workspace::git::apply::CheckedPatch;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::git::worktree::creation::{
    CreateWorktreeInput, NameCollision, WorktreeCreator, WorktreeNameRequest,
};
use sidekicks_workspace::git::worktree::naming::suggest_tail_for;
use sidekicks_workspace::git::worktree::removal::WorktreeRemoval;

use super::{CloudMethods, first_attempt, internal, not_ready, unavailable, update};
use crate::ipc::handlers::session::import::SessionImports;

/// Services shared with the ordinary worktree, import and Undo methods.
pub(crate) struct BringBack {
    /// The daemon's Git runner, also used to read the branch at submission.
    pub(crate) git: GitRunner,
    /// The shared checkout hold for a merge and its checkpoint.
    pub(crate) checkout_lock: Arc<KeyedLock<PathBuf>>,
    /// Parent of each session's checkpoint copies.
    pub(crate) data_folder: PathBuf,
    /// Makes a clean checkout for a returned conversation.
    pub(crate) creator: Arc<WorktreeCreator>,
    /// Retires an unclaimed checkout after a failure.
    pub(crate) removal: Arc<WorktreeRemoval>,
    /// Imports one provider conversation into the checkout.
    pub(crate) imports: Arc<SessionImports>,
}

impl CloudMethods {
    /// Reads one ready attempt from the submitting account, or refuses the attempt.
    pub(super) async fn diff(
        &self,
        request: CloudTaskAttemptRequest,
    ) -> Result<CloudTaskDiffReadResponse, HandlerError> {
        let (account, work) = self.work(request.task_id.clone()).await?;
        match work {
            CloudWork::Task(task) => self.attempt(account, &task, request).await,
            CloudWork::FailedTask(_) => Err(not_ready().into()),
            CloudWork::Session(_) => Err(DomainError::new(
                "A cloud session has no diff.",
                RefusalCode::CloudTaskDiffUnsupported,
            )
            .into()),
        }
    }

    async fn attempt(
        &self,
        account: ProviderAccountId,
        task: &CloudTaskReported,
        request: CloudTaskAttemptRequest,
    ) -> Result<CloudTaskDiffReadResponse, HandlerError> {
        if task.state != CloudTaskState::Ready {
            return Err(not_ready().into());
        }
        let attempt = request.attempt.unwrap_or_else(first_attempt);
        if attempt.get() > task.attempts.get() {
            return Err(DomainError::new(
                "This task has no such attempt.",
                RefusalCode::CloudTaskAttemptMissing,
            )
            .into());
        }
        let Some(ProviderCloudTasks::Tasks(driver)) =
            self.poller.providers.lookup(&task.provider)?.cloud_tasks()
        else {
            return Err(not_ready().into());
        };
        let task_id = request.task_id;
        let diff = driver
            .diff(task.session_id, account, task_id.clone(), attempt)
            .await
            .map_err(|error| unavailable(&task.provider, error))?;
        Ok(CloudTaskDiffReadResponse {
            task_id,
            attempt,
            diff,
        })
    }

    /// Applies a ready attempt or pulls a conversation into a new session.
    pub(super) async fn apply(
        &self,
        request: CloudTaskAttemptRequest,
    ) -> Result<CloudTaskApplyResponse, HandlerError> {
        let (account, work) = self.work(request.task_id.clone()).await?;
        let mut task = match work {
            CloudWork::Task(task) => task,
            CloudWork::FailedTask(_) => return Err(not_ready().into()),
            CloudWork::Session(session) => return self.pull(account, session).await,
        };
        if task.bring_back.is_some() {
            return Err(apply_failed(
                "Undo the last bring-back before applying another attempt.",
            ));
        }
        let diff = self.attempt(account, &task, request).await?;
        let folder = self.folder(task.session_id).await?;
        let root = folder
            .working_folder
            .ok_or_else(|| apply_failed("The session has no working folder."))?;
        let mut patch = CheckedPatch::prepare(
            &self.bring_back.checkout_lock,
            self.bring_back.git.clone(),
            folder.place.clone(),
            &root,
            diff.diff,
        )
        .await
        .map_err(apply_failed)?;
        // The preceding application may have finished while this one waited for the checkout.
        if self.work(task.task_id.clone()).await?.1 != CloudWork::Task(task.clone()) {
            return Err(apply_failed("The task changed while bringing it back."));
        }
        let snapshot_id = self
            .checkpoint(
                &patch,
                folder.place.as_ref(),
                task.session_id,
                task.task_id.clone(),
            )
            .await?;
        let result = patch.apply().await.map_err(apply_failed)?;
        let writes = patch
            .paths()
            .map(|path| Ok((snapshot_id.clone(), stored_path(&path)?)))
            .collect::<Result<Vec<_>, HandlerError>>()?;
        let transactional_prelude = sidekicks_session::checkpoints::after_images::capture_writes(
            &self.bring_back.git,
            folder.place.as_ref(),
            CheckoutSource::unbound_git(patch.root()),
            writes,
        )
        .await;
        let bring_back = if result.skipped.is_empty() && result.conflicts.is_empty() {
            CloudBringBack::Applied { snapshot_id }
        } else {
            CloudBringBack::Partial {
                snapshot_id,
                skipped_paths: result.skipped,
                conflicting_paths: result.conflicts,
            }
        };
        task.bring_back = Some(bring_back.clone());
        let draft = update(task.session_id, CloudWork::Task(task))?;
        self.poller
            .appender
            .append(
                draft,
                SessionEventLinkage {
                    transactional_prelude,
                    ..SessionEventLinkage::default()
                },
            )
            .await
            .map_err(internal)?;
        Ok(CloudTaskApplyResponse::Task { bring_back })
    }

    async fn checkpoint(
        &self,
        patch: &CheckedPatch<'_>,
        place: Option<&Place>,
        session: SessionId,
        task_id: CloudTaskId,
    ) -> Result<SnapshotId, HandlerError> {
        let _copies = COPIES_LOCK.read(session).await;
        let paths = if let Some(Place::Wsl(distribution)) = place {
            let mut kept = Vec::new();
            for path in patch.paths() {
                let (parent, copy) = CopyStore::keep_in_distribution(
                    self.bring_back.git.spawner(),
                    distribution,
                    session,
                    &path,
                    Some(patch.root()),
                )
                .await
                .map_err(apply_failed)?;
                kept.push((path, parent, copy));
            }
            kept
        } else {
            let folder = session_storage_folder(&self.bring_back.data_folder, &session);
            let mut paths = Vec::new();
            for path in patch.paths() {
                let parent = resolve_real_location(path.parent().expect("a path in the checkout"))
                    .await
                    .map_err(apply_failed)?;
                if !parent.starts_with(patch.root()) {
                    return Err(apply_failed("A patch path leaves the checkout."));
                }
                paths.push((path, parent));
            }
            tokio::task::spawn_blocking(move || {
                let copies = CopyStore::open(&folder).map_err(apply_failed)?;
                paths
                    .into_iter()
                    .map(|(path, parent)| {
                        let copy = copies.keep_file_copy(&path).map_err(apply_failed)?;
                        Ok((path, parent, copy))
                    })
                    .collect::<Result<Vec<_>, HandlerError>>()
            })
            .await
            .map_err(internal)??
        };
        // A separate run key keeps this point out of the session's active turn. The event,
        // point and file rows are durable together before Git may change a single file.
        let id = mint_uuid_v7();
        let snapshot_id = SnapshotId::new(id.to_string()).expect("a UUID is a snapshot id");
        let run = RunId::try_from(id).expect("a UUID is a run id");
        let mut statements = vec![insert_anchor_checkpoint_statement(
            &snapshot_id,
            session,
            run,
            SafeInt::new(1).expect("one turn"),
            RUN_START_POSITION,
            None,
            None,
        )];
        for (path, parent, copy) in paths {
            let content = match copy {
                FileCopyOutcome::Gone => CheckpointVersionContent::Created,
                FileCopyOutcome::Copied {
                    hash,
                    mode,
                    line_count,
                } => CheckpointVersionContent::Copy {
                    hash,
                    mode: CopyMode::Permissions(mode),
                    line_count,
                },
                FileCopyOutcome::Link | FileCopyOutcome::SpecialFile => {
                    return Err(apply_failed(format!(
                        "Cannot keep a copy of {}.",
                        path.display()
                    )));
                }
            };
            statements.push(insert_version_statement(
                &snapshot_id,
                &CheckpointVersion {
                    path: stored_path(&path)?,
                    parent_real_path: stored_path(&parent)?,
                    leg: CheckpointVersionLeg::BringBack,
                    content,
                    window_id: None,
                    tool_call_id: None,
                },
            ));
        }
        let draft = SessionEventDraft::of_session(
            session,
            &SessionEvent::CloudTaskCheckpointed(CloudTaskCheckpointedPayload {
                task_id,
                snapshot_id: snapshot_id.clone(),
            }),
        )
        .map_err(internal)?;
        self.poller
            .appender
            .append(
                draft,
                SessionEventLinkage {
                    transactional_prelude: statements,
                    ..SessionEventLinkage::default()
                },
            )
            .await
            .map_err(internal)?;
        Ok(snapshot_id)
    }

    async fn pull(
        &self,
        account: ProviderAccountId,
        session: CloudSession,
    ) -> Result<CloudTaskApplyResponse, HandlerError> {
        let Some(ProviderCloudTasks::Sessions(driver)) = self
            .poller
            .providers
            .lookup(&session.provider)?
            .cloud_tasks()
        else {
            return Err(not_ready().into());
        };
        let repository = self
            .folder(session.session_id)
            .await?
            .repository
            .ok_or_else(|| apply_failed("The project is no longer attached."))?;
        let worktree_id = WorktreeId::try_from(mint_uuid_v7()).expect("a UUID is a worktree id");
        let mut name = suggest_tail_for(session.title.as_str());
        if name.is_empty() {
            name.push_str("cloud");
        }
        let worktree = self
            .bring_back
            .creator
            .create(CreateWorktreeInput {
                worktree_id,
                repo_mount_id: repository.repo_mount_id,
                session_id: session.session_id,
                run_id: None,
                name: WorktreeNameRequest::Tail(name),
                on_collision: NameCollision::Suffix,
                base_ref: None,
                carry_uncommitted_from: None,
                actor: None,
                correlation_id: None,
            })
            .await
            .map_err(apply_failed)?;
        let result = async {
            let local_id = driver
                .pull(
                    self.terminal.clone(),
                    session.session_id,
                    account.clone(),
                    session.task_id,
                    worktree.fs_root.clone(),
                )
                .await
                .map_err(|error| unavailable(&session.provider, error))?;
            self.bring_back
                .imports
                .import_worktree(
                    session.session_id,
                    worktree,
                    session.provider,
                    account,
                    local_id,
                    session.title.as_str().to_owned(),
                )
                .await
        }
        .await;
        if result.is_err() {
            // A pull can leave work behind even when import fails. Keep it with the removed trees.
            self.bring_back
                .removal
                .retire(&WorktreeRetireRequest {
                    worktree_id,
                    discard: true,
                })
                .await?;
        }
        Ok(CloudTaskApplyResponse::Session {
            session_id: result?,
        })
    }
}

fn stored_path(path: &Path) -> Result<FilesystemPath, HandlerError> {
    let name = path
        .to_str()
        .ok_or_else(|| apply_failed("A path cannot be saved for Undo."))?;
    FilesystemPath::new(name.to_owned()).map_err(apply_failed)
}

fn apply_failed(reason: impl std::fmt::Display) -> HandlerError {
    DomainError::new(reason.to_string(), RefusalCode::CloudTaskApplyFailed).into()
}
