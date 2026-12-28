//! A task changes the session's checkout under a file checkpoint. A conversation instead
//! becomes a separate session in a fresh worktree.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::cloud::{
    CloudBringBack, CloudSession, CloudTaskApplyRequest, CloudTaskApplyResponse, CloudTaskAttempt,
    CloudTaskAttemptRequest, CloudTaskCheckpointedPayload, CloudTaskDiffReadResponse,
    CloudTaskReported, CloudTaskRevision, CloudTaskState, CloudTaskUpdatedPayload, CloudWork,
};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::session::restore::SnapshotId;
use sidekicks_contracts::transcript::turn_attribution::RUN_START_POSITION;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::worktree::lifecycle::{WorktreeId, WorktreeRetireRequest};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::cloud::store::PendingBringBack;
use sidekicks_provider::cloud::{CloudOperation, ProviderCloudTasks};
use sidekicks_session::checkpoints::after_images::{
    PendingPatchCopies, complete_patch, record_patch,
};
use sidekicks_session::checkpoints::copies::{COPIES_LOCK, CopyStore, FileCopyOutcome};
use sidekicks_session::checkpoints::schema::{CheckpointVersionContent, CheckpointVersionLeg};
use sidekicks_session::checkpoints::store::{
    CheckpointVersion, insert_anchor_checkpoint_statement, insert_version_statement,
};
use sidekicks_session::run::checkout::RunCheckout;
use sidekicks_std::keyed_lock::read_write::KeyReadHold;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::database::schema::session_directory::read_session_state_through;
use sidekicks_store::database::writer::WriteError;
use sidekicks_store::events::log_service::{EventAppendError, SessionAppendRefusal};
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventDraft, SessionEventLinkage,
};
use sidekicks_store::events::session::ownership::writable_through;
use sidekicks_workspace::git::apply::CheckedPatch;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::turn_snapshot::folder_work::OwnerFolderWork;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::git::worktree::creation::{
    CreateWorktreeInput, NameCollision, WorktreeCreator, WorktreeNameRequest,
};
use sidekicks_workspace::git::worktree::naming::suggest_tail_for;
use sidekicks_workspace::git::worktree::removal::WorktreeRemoval;

use super::{
    CloudMethods, CloudReadError, WorkUse, first_attempt, internal, not_ready, unavailable,
};
use crate::ipc::handlers::session::import::SessionImports;

/// Services shared with the ordinary worktree, import and Undo methods.
pub(crate) struct BringBack {
    /// The daemon's Git runner, also used to read the branch at submission.
    pub(crate) git: GitRunner,
    /// The shared checkout hold for a merge and its checkpoint.
    pub(crate) checkout_lock: Arc<KeyedLock<PathBuf>>,
    /// Exclude a concurrent purge until the claim is durable and settled.
    pub(crate) transition_lock: Arc<KeyedLock<SessionId>>,
    /// Keep blocking copy and publication calls under the daemon stop.
    pub(crate) folder_work: OwnerFolderWork,
    /// Parent of each session's checkpoint copies.
    pub(crate) data_folder: RemovalRoot,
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
        let (account, work, _) = self.work(request.task_id.clone(), WorkUse::Read).await?;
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
        let target = self
            .poller
            .store
            .target(
                task.session_id,
                task.provider.clone(),
                account,
                CloudOperation::Diff,
            )
            .await
            .map_err(internal)?
            .ok_or_else(cloud_unavailable)?;
        let diff = driver
            .diff(target, task_id.clone(), attempt)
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
        selection: CloudTaskApplyRequest,
    ) -> Result<CloudTaskApplyResponse, HandlerError> {
        let _admission = self.begin_action()?;
        let request = selection.target;
        let (account, work, revision) = self.work(request.task_id.clone(), WorkUse::Apply).await?;
        if selection.revision != revision {
            return Err(apply_failed(
                "The task changed. Check it before bringing it back.",
            ));
        }
        let task = match work {
            CloudWork::Task(task) => task,
            CloudWork::FailedTask(_) => return Err(not_ready().into()),
            CloudWork::Session(session) => {
                if request.attempt.is_some() {
                    return Err(apply_failed("A cloud conversation has no attempts."));
                }
                let transition = self
                    .bring_back
                    .transition_lock
                    .acquire(session.session_id)
                    .await;
                self.active_session(&transition).await?;
                // A pull may have committed while this window waited for the session.
                let (_, _, current) = self.work(request.task_id, WorkUse::Apply).await?;
                if current != revision {
                    return Err(apply_failed("This conversation was already brought back."));
                }
                return Box::pin(self.pull(account, session)).await;
            }
        };
        if task.bring_back.is_some() {
            return Err(apply_failed(
                "Undo the last bring-back before applying another attempt.",
            ));
        }
        let transition = self
            .bring_back
            .transition_lock
            .acquire(task.session_id)
            .await;
        self.active_session(&transition).await?;
        let diff = self.attempt(account, &task, request).await?;
        let folder = self.folder(task.session_id).await?;
        let repository = folder
            .repository
            .as_ref()
            .ok_or_else(|| apply_failed("The project is no longer attached"))?;
        let source =
            CheckoutSource::project(&self.bring_back.git, &self.poller.store.reads, &folder)
                .await
                .map_err(apply_failed)?
                .ok_or_else(|| apply_failed("Working folder changed"))?;
        let checkout = RunCheckout {
            source,
            place: folder.place.clone(),
            repo_mount_id: repository.repo_mount_id,
            lineage_id: repository.lineage_id,
        };
        let copies = Arc::new(COPIES_LOCK.read(task.session_id).await);
        let mut patch = CheckedPatch::prepare(
            &self.bring_back.checkout_lock,
            &self.bring_back.git,
            folder.place.as_ref(),
            &checkout.source,
            diff.diff,
        )
        .await
        .map_err(apply_failed)?;
        // The preceding application may have finished while this one waited for the checkout.
        let (_, current, seen) = self.work(task.task_id.clone(), WorkUse::Apply).await?;
        if seen != revision || current != CloudWork::Task(task.clone()) {
            return Err(apply_failed("The task changed while bringing it back."));
        }
        let claim = self
            .checkpoint(&mut patch, &checkout, task, revision, diff.attempt, &copies)
            .await?;
        if self.folder(claim.task.session_id).await? != folder {
            let missed = claim.planned_paths.iter().cloned().collect();
            self.finish(claim, Some(missed)).await?;
            return Err(apply_failed("Working folder changed"));
        }
        // If the guest timed out or the completion append fails, leave the durable
        // claim for reconciliation. A retry cannot publish this patch again.
        let missed = patch
            .apply(&self.bring_back.folder_work)
            .await
            .map_err(apply_failed)?;
        let bring_back = self
            .finish(claim, Some(missed))
            .await?
            .ok_or_else(|| apply_failed("The working files changed."))?;
        Ok(CloudTaskApplyResponse::Task { bring_back })
    }

    /// The same transition excludes capture and removal through the effect and its receipt.
    pub(super) async fn active_session(
        &self,
        transition: &KeyHold<'_, SessionId>,
    ) -> Result<(), HandlerError> {
        let session = *transition.key();
        if !writable_through::<CloudReadError>(&self.poller.store.reads, session)
            .await
            .map_err(internal)?
        {
            return Err(HandlerError::Refused(SessionAppendRefusal::ReadOnly.into()));
        }
        let state = read_session_state_through::<CloudReadError>(&self.poller.store.reads, session)
            .await
            .map_err(internal)?;
        if (self.read_bound)(&session).is_some()
            || matches!(
                state,
                None | Some(SessionState::PurgeRequested | SessionState::Closed)
            )
        {
            return Err(DomainError::new(
                "This session can no longer change cloud work.",
                RefusalCode::ProviderUnavailable,
            )
            .into());
        }
        Ok(())
    }

    /// Resolve a startup claim without reapplying the patch. An unreadable
    /// checkout keeps its claim for a later recovery.
    pub(super) async fn recover_bring_back(
        &self,
        id: PendingBringBack,
    ) -> Result<(), HandlerError> {
        let transition = self.bring_back.transition_lock.acquire(id.session_id).await;
        // Startup and a release can both discover the same claim. Only one can finish it.
        let Some(claim) = self
            .poller
            .store
            .pending_bring_back(id, Arc::clone(&self.read_bound))
            .await
            .map_err(internal)?
        else {
            return Ok(());
        };
        self.active_session(&transition).await?;
        let _copies = COPIES_LOCK.read(claim.task.session_id).await;
        self.finish(claim, None).await?;
        Ok(())
    }

    async fn finish(
        &self,
        claim: CloudTaskCheckpointedPayload,
        missed: Option<BTreeSet<FilesystemPath>>,
    ) -> Result<Option<CloudBringBack>, HandlerError> {
        let result = complete_patch(
            &self.bring_back.checkout_lock,
            &self.poller.store.reads,
            &self.bring_back.git,
            &self.bring_back.folder_work,
            &claim,
            missed,
        )
        .await
        .map_err(internal)?;
        let mut task = claim.task;
        let snapshot_id = claim.snapshot_id;
        // A successful withdrawal can leave a kept copy without a version.
        let _removed =
            (!result.statements.is_empty()).then(|| PendingPatchCopies::new(task.session_id));
        let (released_snapshot_id, retained_file_count) = if result.untouched {
            (Some(snapshot_id), None)
        } else {
            let retained = claim.planned_paths.len() - result.statements.len();
            let bring_back = if result.skipped.is_empty() && result.conflicts.is_empty() {
                CloudBringBack::Applied { snapshot_id }
            } else {
                CloudBringBack::Partial {
                    snapshot_id,
                    skipped_paths: result.skipped,
                    conflicting_paths: result.conflicts,
                }
            };
            task.bring_back = Some(bring_back);
            (
                None,
                Some(SafeInt::<1>::new(retained as u64).expect("a nonempty file checkpoint")),
            )
        };
        let bring_back = task.bring_back.clone();
        let draft = SessionEventDraft::of_session(
            task.session_id,
            &SessionEvent::CloudTaskUpdated(CloudTaskUpdatedPayload {
                task: CloudWork::Task(task),
                imported_session_id: None,
                released_snapshot_id,
                retained_file_count,
            }),
        )
        .map_err(internal)?;
        self.poller
            .appender
            .append(
                draft,
                SessionEventLinkage {
                    transactional_prelude: result.statements,
                    ..SessionEventLinkage::default()
                },
            )
            .await
            .map_err(internal)?;
        Ok(bring_back)
    }

    async fn checkpoint(
        &self,
        patch: &mut CheckedPatch<'_>,
        checkout: &RunCheckout,
        task: CloudTaskReported,
        revision: CloudTaskRevision,
        attempt: CloudTaskAttempt,
        copies: &Arc<KeyReadHold<'static, SessionId>>,
    ) -> Result<CloudTaskCheckpointedPayload, HandlerError> {
        let session = task.session_id;
        // Both the sweep hold and failed-keep marker must outlive a
        // cancelled caller while a blocking copy is completing.
        let pending = (PendingPatchCopies::new(session), Arc::clone(copies));
        let data = self.bring_back.data_folder.clone();
        let paths: Vec<_> = patch.paths().collect();
        let (paths, (pending, _copies)) = if matches!(&checkout.place, Some(Place::Wsl(_))) {
            let mut pending = pending;
            let mut kept = Vec::with_capacity(paths.len());
            for (index, path) in paths.into_iter().enumerate() {
                let (parent, file) = patch.guest_original(index).await.map_err(apply_failed)?;
                let copy = if let Some((mode, bytes)) = file {
                    let data = data.clone();
                    let (copy, guard) = self
                        .bring_back
                        .folder_work
                        .run_blocking(move || {
                            let copies = CopyStore::open(data, session).map_err(apply_failed)?;
                            let (hash, line_count) = copies
                                .keep_copy_from(bytes.as_ref())
                                .map_err(apply_failed)?;
                            Ok::<_, HandlerError>((
                                FileCopyOutcome::Copied {
                                    hash,
                                    line_count,
                                    mode,
                                },
                                pending,
                            ))
                        })
                        .await
                        .map_err(internal)??;
                    pending = guard;
                    copy
                } else {
                    FileCopyOutcome::Gone {
                        creation_mode: None,
                    }
                };
                kept.push((path, parent, copy));
            }
            (kept, pending)
        } else {
            let source = checkout.source.clone();
            self.bring_back
                .folder_work
                .run_blocking(move || {
                    let copies = CopyStore::open(data, session).map_err(apply_failed)?;
                    let kept = paths
                        .into_iter()
                        .map(|path| {
                            let (parent, copy) = copies
                                .keep_file_copy(&source, &path)
                                .map_err(apply_failed)?;
                            Ok((path, parent, copy))
                        })
                        .collect::<Result<Vec<_>, HandlerError>>()?;
                    Ok::<_, HandlerError>((kept, pending))
                })
                .await
                .map_err(internal)??
        };
        // A separate run key keeps this point out of the session's active turn. The event,
        // point and file rows are durable together before publication.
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
        for ((path, parent, copy), change) in paths.into_iter().zip(patch.changes()) {
            let content = match (copy, &change.before) {
                (FileCopyOutcome::Gone { .. }, None) => CheckpointVersionContent::Created,
                (
                    FileCopyOutcome::Copied {
                        hash,
                        mode,
                        line_count,
                    },
                    Some(file),
                ) if hash.as_str() == file.digest && mode == file.mode => {
                    CheckpointVersionContent::Copy {
                        hash,
                        mode,
                        line_count,
                    }
                }
                _ => {
                    return Err(apply_failed(format!(
                        "Cannot keep a copy of {}.",
                        path.display()
                    )));
                }
            };
            let insert = insert_version_statement(
                &snapshot_id,
                &CheckpointVersion {
                    path: stored_path(&path)?,
                    parent_real_path: stored_path(&parent)?,
                    leg: CheckpointVersionLeg::BringBack,
                    content,
                    window_id: None,
                    tool_call_id: None,
                },
            );
            statements.push(insert);
            statements.push(record_patch(&snapshot_id, checkout, change));
        }
        let claim = CloudTaskCheckpointedPayload {
            task,
            revision,
            attempt,
            snapshot_id,
            planned_paths: patch
                .changes()
                .iter()
                .map(|change| change.name.clone())
                .collect(),
            skipped_paths: patch.skipped(),
            conflicting_paths: patch
                .changes()
                .iter()
                .filter(|change| change.conflict)
                .map(|change| change.name.clone())
                .collect(),
        };
        let draft = SessionEventDraft::of_session(
            session,
            &SessionEvent::CloudTaskCheckpointed(claim.clone()),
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
            .map_err(|error| match error {
                SessionEventAppendError::Append(EventAppendError::Write(WriteError::Refused {
                    ..
                })) => apply_failed("The task changed while bringing it back."),
                error @ (SessionEventAppendError::OccurredAt(_)
                | SessionEventAppendError::Append(_)) => internal(error),
            })?;
        pending.recorded();
        Ok(claim)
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
        let target = self
            .poller
            .store
            .target(
                session.session_id,
                session.provider.clone(),
                account.clone(),
                CloudOperation::Pull,
            )
            .await
            .map_err(internal)?
            .ok_or_else(cloud_unavailable)?;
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
                cancel_before_queue: None,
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
                    target,
                    session.task_id.clone(),
                    worktree.fs_root.clone(),
                )
                .await
                .map_err(|error| unavailable(&session.provider, error))?;
            self.bring_back
                .imports
                .import_worktree(session, worktree, account, local_id)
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

fn cloud_unavailable() -> DomainError {
    DomainError::new(
        "The installed provider doesn’t offer this cloud action.",
        RefusalCode::ProviderUnavailable,
    )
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
