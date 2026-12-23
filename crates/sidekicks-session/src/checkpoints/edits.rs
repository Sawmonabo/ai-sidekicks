//! The copy kept before an agent's edit tool writes a file: the file as it stood, copied into the
//! session's copies folder and recorded under the session's newest checkpoint, once per path in
//! that checkpoint. A copy that fails is recorded as failed, named by the edit's tool call, so the
//! hook that holds the edit is answered either way.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::directory::lookups::read_session_place;
use futures::future::BoxFuture;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::SnapshotId;
use sidekicks_platforms::Spawner;
use sidekicks_provider::port::edit_checkpoint::{EditCheckpoint, EditCheckpointRequest};
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_std::keyed_lock::read_write::KeyReadHold;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::git::turn_snapshot::folder_work::OwnerFolderWork;
use tokio::task::JoinError;

use crate::checkpoints::copies::{
    COPIES_LOCK, CopyStore, FileCopyError, FileCopyOutcome, mark_unnamed_keep_session,
};
use crate::checkpoints::schema::{
    CheckpointVersionContent, CheckpointVersionLeg, CopyMode, NotKeptReason,
};
use crate::checkpoints::shadows::recorded_path;
use crate::checkpoints::store::{
    CheckpointVersion, holds_path, insert_version_statement, newest_checkpoint,
};

/// The statements an edit's copy prepares on a pooled connection: the session place, its newest
/// checkpoint and the probe of whether it already holds the path.
pub const EDIT_CHECKPOINTS_STATEMENT_CAPACITY: usize = 3;

/// Why the checkpoint an edit falls under could not be read; that edit is not recorded.
#[derive(Debug, thiserror::Error)]
enum EditCheckpointReadError {
    /// The read pool did not run the read.
    #[error("the read pool did not run the edit's read")]
    Pool(#[from] DatabaseReadError),
    /// A later write could not invalidate this path's previous result.
    #[error("the edit's previous file state could not be cleared")]
    Write(#[from] sidekicks_store::database::writer::WriteError),
    /// SQLite refused a read, or a stored column does not read as its type.
    #[error("the session's newest checkpoint or its versions of the path could not be read")]
    Read(#[from] rusqlite::Error),
}

/// Why an edit's copy, or the real path of its folder, could not be kept; the edit is recorded as
/// failed.
#[derive(Debug, thiserror::Error)]
enum EditCopyError {
    /// The session's copies folder could not be made.
    #[error("the session's copies folder could not be made")]
    Folder(#[source] io::Error),
    /// The file could not be copied.
    #[error(transparent)]
    Copy(#[from] FileCopyError),
    /// The copy's task did not finish.
    #[error("the edit's copy did not finish")]
    Unfinished(#[source] JoinError),
    /// The real path of the file's folder could not be read, or no row can hold it.
    #[error("the real path of the edited file's folder could not be read")]
    ParentRealPath(#[source] io::Error),
}

enum EditCopy {
    Keep,
    Uncovered,
}

// The blocking copy can outlive a canceled edit. It keeps its share of the lock and marks
// anything left unnamed for the next sweep, even if the caller has stopped waiting.
struct PendingCopy {
    _hold: KeyReadHold<'static, SessionId>,
    unnamed: Option<SessionId>,
}

impl Drop for PendingCopy {
    fn drop(&mut self) {
        if let Some(session_id) = self.unnamed {
            mark_unnamed_keep_session(session_id);
        }
    }
}

/// The edit leg's checkpoint service: it keeps a copy of each file an agent's edit tool is about
/// to write, in each session's storage folder under the daemon's data folder.
pub struct EditCheckpoints {
    spawner: Spawner,
    /// The paths shared with file triggers, including repeat edits in one turn.
    pub file_writes: sidekicks_workflow::engine::files::WorkflowFileWrites,
    /// The pool the newest checkpoint and the probe are read through.
    reads: Arc<DatabaseReadPool>,
    /// The writer each version is recorded through.
    writer: Arc<DatabaseWriter>,
    /// The daemon's data folder, which holds each session's storage folder.
    data_folder: PathBuf,
    /// The file work the stop waits for, which each copy runs as.
    folder_work: OwnerFolderWork,
}

impl EditCheckpoints {
    /// The service reading checkpoints through `reads`, recording versions through `writer`, and
    /// keeping copies in each session's storage folder under `data_folder`, each copy run as
    /// `folder_work`.
    pub fn new(
        spawner: Spawner,
        reads: Arc<DatabaseReadPool>,
        writer: Arc<DatabaseWriter>,
        data_folder: PathBuf,
        folder_work: OwnerFolderWork,
    ) -> Self {
        Self {
            spawner,
            file_writes: sidekicks_workflow::engine::files::WorkflowFileWrites::default(),
            reads,
            writer,
            data_folder,
            folder_work,
        }
    }

    // Records what stands at the request's path under the session's newest checkpoint, unless the
    // checkpoint already holds the path; every failure is logged, and none reaches the caller.
    async fn record(&self, request: EditCheckpointRequest, copy: EditCopy) {
        let EditCheckpointRequest {
            session_id,
            path,
            tool_call_id,
        } = request;
        let tool_call = tool_call_id.as_ref().map(ToolCallId::as_str);
        // A relative path would be opened against the daemon's own folder, and an undo would
        // remove it there.
        let Some(edited) = EditedPath::of(&path) else {
            tracing::warn!(
                %session_id,
                tool_call_id = tool_call,
                path = %path.display(),
                "an edit's path is not absolute or no row can hold it, so the edit was not recorded"
            );
            return;
        };
        let (checkpoint_id, place) =
            match self.checkpoint_without(session_id, &edited.recorded).await {
                Ok(Some(checkpoint_id)) => checkpoint_id,
                Ok(None) => return,
                Err(error) => {
                    tracing::error!(
                        %session_id,
                        tool_call_id = tool_call,
                        path = %path.display(),
                        error = &error as &(dyn Error + 'static),
                        "an edit's checkpoint could not be read, so the edit was not recorded"
                    );
                    return;
                }
            };
        let distribution = sidekicks_workspace::wsl::distribution_place(place.as_ref());
        if distribution.is_none() && !path.is_absolute() {
            tracing::warn!(%session_id,path=%path.display(),"an edit path is not absolute in this session");
            return;
        }
        let mut pending = None;
        let (content, parent_real_path) = match copy {
            EditCopy::Keep => {
                let (content, parent_real_path) = if let Some(distribution) = distribution {
                    let hold = COPIES_LOCK.read(session_id).await;
                    match CopyStore::keep_in_distribution(
                        &self.spawner,
                        distribution,
                        session_id,
                        &path,
                        None,
                    )
                    .await
                    {
                        Ok((parent, copied)) => {
                            pending = Some(PendingCopy {
                                _hold: hold,
                                unnamed: matches!(copied, FileCopyOutcome::Copied { .. })
                                    .then_some(session_id),
                            });
                            (
                                Ok(content_of(copied)),
                                recorded_path(&parent).map_err(EditCopyError::ParentRealPath),
                            )
                        }
                        Err(error) => (
                            Err(EditCopyError::Copy(FileCopyError::Io(error))),
                            Ok(edited.recorded_parent.clone()),
                        ),
                    }
                } else {
                    let content = self.copy(session_id, &path, &mut pending).await;
                    (content, parent_real_path(edited.parent).await)
                };
                for error in [content.as_ref().err(), parent_real_path.as_ref().err()]
                    .into_iter()
                    .flatten()
                {
                    tracing::warn!(
                        %session_id,
                        tool_call_id = tool_call,
                        path = %path.display(),
                        error = error as &(dyn Error + 'static),
                        "an edit's file could not be kept, so the edit is recorded as failed"
                    );
                }
                match (content, parent_real_path) {
                    (Ok(content), Ok(parent_real_path)) => (content, parent_real_path),
                    (_, parent_real_path) => (
                        failed_copy(),
                        parent_real_path.unwrap_or(edited.recorded_parent),
                    ),
                }
            }
            // No file-system work after the driver's deadline.
            EditCopy::Uncovered => (failed_copy(), edited.recorded_parent),
        };
        let version = CheckpointVersion {
            path: edited.recorded,
            leg: CheckpointVersionLeg::Edit,
            content,
            parent_real_path,
            window_id: None,
            tool_call_id: tool_call_id.clone(),
        };
        let written = self
            .writer
            .write(vec![insert_version_statement(&checkpoint_id, &version)])
            .await;
        if written.is_ok()
            && matches!(version.content, CheckpointVersionContent::Copy { .. })
            && let Some(pending) = &mut pending
        {
            pending.unnamed = None;
        }
        if let Err(error) = written {
            tracing::error!(
                %session_id,
                tool_call_id = tool_call,
                path = %path.display(),
                error = &error as &(dyn Error + 'static),
                "an edit's version could not be written, so the edit was not recorded"
            );
        }
    }

    async fn copy(
        &self,
        session_id: SessionId,
        path: &Path,
        pending: &mut Option<PendingCopy>,
    ) -> Result<CheckpointVersionContent, EditCopyError> {
        let hold = COPIES_LOCK.read(session_id).await;
        let owner_folder = session_storage_folder(&self.data_folder, &session_id);
        let path = path.to_path_buf();
        let (copied, guard) = self
            .folder_work
            .run_blocking(move || {
                let copies = CopyStore::open(&owner_folder).map_err(EditCopyError::Folder)?;
                let copied = copies.keep_file_copy(&path)?;
                let guard = PendingCopy {
                    _hold: hold,
                    unnamed: matches!(copied, FileCopyOutcome::Copied { .. }).then_some(session_id),
                };
                Ok::<_, EditCopyError>((copied, guard))
            })
            .await
            .map_err(EditCopyError::Unfinished)??;
        *pending = Some(guard);
        Ok(content_of(copied))
    }

    // The session's newest checkpoint where it does not hold `path` yet; `None` where it does, or
    // where the session has none, which is logged.
    async fn checkpoint_without(
        &self,
        session_id: SessionId,
        path: &FilesystemPath,
    ) -> Result<Option<(SnapshotId, Option<Place>)>, EditCheckpointReadError> {
        let probed = path.clone();
        let newest = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let Some(newest) = newest_checkpoint(reader, session_id)? else {
                    return Ok::<_, EditCheckpointReadError>(None);
                };
                let run_id = newest.checkpoint.run_id;
                let checkpoint_id = newest.checkpoint.checkpoint_id;
                let is_held = holds_path(reader, &checkpoint_id, &probed)?;
                Ok(Some((
                    checkpoint_id,
                    is_held,
                    run_id,
                    read_session_place(reader, &session_id)?,
                )))
            })
            .await?;
        let Some((checkpoint_id, is_held, run_id, place)) = newest else {
            // An edit runs inside a turn whose prompt wrote a checkpoint.
            tracing::warn!(
                %session_id,
                "an edit ran in a session with no checkpoint, so it was not recorded"
            );
            return Ok(None);
        };
        if let Err(error) = self
            .file_writes
            .agent_edit(run_id, PathBuf::from(path.as_str()))
            .await
        {
            tracing::warn!(%session_id, %error, "could not record the edit for workflow review");
        }
        if is_held {
            self.writer
                .write(vec![super::after_images::record(
                    &checkpoint_id,
                    path,
                    None,
                )])
                .await?;
            return Ok(None);
        }
        Ok(Some((checkpoint_id, place)))
    }
}

impl EditCheckpoint for EditCheckpoints {
    fn keep_before_edit(&self, request: EditCheckpointRequest) -> BoxFuture<'_, ()> {
        Box::pin(self.record(request, EditCopy::Keep))
    }

    fn record_uncovered(&self, request: EditCheckpointRequest) -> BoxFuture<'_, ()> {
        Box::pin(self.record(request, EditCopy::Uncovered))
    }
}

fn content_of(copied: FileCopyOutcome) -> CheckpointVersionContent {
    match copied {
        FileCopyOutcome::Copied {
            hash,
            mode,
            line_count,
        } => CheckpointVersionContent::Copy {
            hash,
            line_count,
            mode: CopyMode::Permissions(mode),
        },
        FileCopyOutcome::Gone => CheckpointVersionContent::Created,
        FileCopyOutcome::Link => CheckpointVersionContent::NotKept {
            reason: NotKeptReason::SymbolicLink,
        },
        FileCopyOutcome::SpecialFile => CheckpointVersionContent::NotKept {
            reason: NotKeptReason::NotARegularFile,
        },
    }
}

fn failed_copy() -> CheckpointVersionContent {
    CheckpointVersionContent::NotKept {
        reason: NotKeptReason::Failed,
    }
}

/// An edited path that is absolute with a file name, and that a row can hold.
struct EditedPath<'path> {
    /// The path as its row records it.
    recorded: FilesystemPath,
    /// Its lexical parent.
    parent: &'path Path,
    /// Its lexical parent as a row records it, where the parent's real path is not named.
    recorded_parent: FilesystemPath,
}

impl<'path> EditedPath<'path> {
    // `None` where `path` is not absolute, has no file name, or no row can hold it.
    fn of(path: &'path Path) -> Option<Self> {
        if (!path.is_absolute() && !path.to_string_lossy().starts_with('/'))
            || path.file_name().is_none()
        {
            return None;
        }
        let parent = path.parent()?;
        Some(Self {
            recorded: recorded_path(path).ok()?,
            parent,
            recorded_parent: recorded_path(parent).ok()?,
        })
    }
}

// The real path of the edited file's folder, a missing folder the edit makes resolved through its
// nearest existing one with the missing names kept, so an undo can tell a moved folder from one
// the edit made.
async fn parent_real_path(parent: &Path) -> Result<FilesystemPath, EditCopyError> {
    resolve_real_location(parent)
        .await
        .and_then(|real| recorded_path(&real))
        .map_err(EditCopyError::ParentRealPath)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use rstest::rstest;
    use rusqlite::Connection;
    use sidekicks_contracts::provider::tool_call::ToolCallId;
    use sidekicks_platforms::{is_superuser, make_unreadable, real_path};
    use sidekicks_provider::port::edit_checkpoint::{EditCheckpoint as _, EditCheckpointRequest};
    use sidekicks_store::data_folder::session_storage_folder;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_workspace::git::turn_snapshot::folder_work::OwnerFolderWork;
    use tempfile::TempDir;

    use super::{EDIT_CHECKPOINTS_STATEMENT_CAPACITY, EditCheckpoints};
    use crate::checkpoints::schema::{
        CheckpointVersionContent, CheckpointVersionLeg, NotKeptReason,
    };
    use crate::checkpoints::shadows::recorded_path;
    use crate::checkpoints::store::tests::Fixture;
    use crate::checkpoints::store::{CheckpointVersion, FailedEdit, failed_edits, versions_after};

    /// A checkpoint database, the service over it, and the data folder its copies go in.
    struct Edits {
        fixture: Fixture,
        service: EditCheckpoints,
        data_folder: TempDir,
    }

    impl Edits {
        async fn new() -> Self {
            let fixture = Fixture::new().await;
            let data_folder = tempfile::tempdir().expect("a data folder");
            let reads = Arc::new(DatabaseReadPool::new(
                fixture.database.path(),
                EDIT_CHECKPOINTS_STATEMENT_CAPACITY,
            ));
            let service = EditCheckpoints::new(
                sidekicks_platforms::Spawner::new(tokio::runtime::Handle::current())
                    .expect("the spawner starts"),
                reads,
                Arc::clone(&fixture.writer),
                data_folder.path().to_path_buf(),
                OwnerFolderWork::default(),
            );
            Self {
                fixture,
                service,
                data_folder,
            }
        }

        /// Keeps `path` before an edit by the test's tool call.
        async fn keep(&self, path: &Path) {
            self.service
                .keep_before_edit(EditCheckpointRequest {
                    session_id: self.fixture.session_id,
                    path: path.to_path_buf(),
                    tool_call_id: Some(tool_call()),
                })
                .await;
        }

        /// Per path, the version an undo of the whole session puts back.
        fn versions(&self) -> Vec<CheckpointVersion> {
            versions_after(
                &self.reader(),
                self.fixture.session_id,
                &self.fixture.checkpoint(0),
                &[],
            )
            .expect("the versions read")
            .into_iter()
            .map(|stored| stored.version)
            .collect()
        }

        fn reader(&self) -> Connection {
            self.fixture.database.reader()
        }

        /// The session's storage folder, which the copies folder is made in.
        fn storage_folder(&self) -> PathBuf {
            session_storage_folder(self.data_folder.path(), &self.fixture.session_id)
        }
    }

    fn tool_call() -> ToolCallId {
        ToolCallId::new("toolu_edit".to_owned()).expect("a test tool call id")
    }

    /// The edit's version of `path` by the test's tool call.
    fn edit_version(
        path: &Path,
        content: CheckpointVersionContent,
        parent_real_path: &Path,
    ) -> CheckpointVersion {
        CheckpointVersion {
            path: recorded_path(path).expect("a test path"),
            leg: CheckpointVersionLeg::Edit,
            content,
            parent_real_path: recorded_path(parent_real_path).expect("a test path"),
            window_id: None,
            tool_call_id: Some(tool_call()),
        }
    }

    // Kills a failed copy read as created or left with no row, and the tool call dropped.
    #[tokio::test]
    async fn an_edit_whose_copy_fails_is_recorded_failed_by_its_tool_call() {
        if is_superuser() {
            return;
        }
        let edits = Edits::new().await;
        edits.fixture.record(0, &[]).await;
        let folder = tempfile::tempdir().expect("a folder");
        let path = folder.path().join("file");
        fs::write(&path, b"abc").expect("the file is written");
        let _unreadable = make_unreadable(&path).expect("the file is made unreadable");

        edits.keep(&path).await;

        let folder_real = real_path(folder.path()).expect("the folder resolves");
        let failed = CheckpointVersionContent::NotKept {
            reason: NotKeptReason::Failed,
        };
        assert_eq!(
            edits.versions(),
            vec![edit_version(&path, failed, &folder_real)]
        );
        assert_eq!(
            failed_edits(
                &edits.reader(),
                edits.fixture.session_id,
                &edits.fixture.checkpoint(0),
                &[],
            )
            .expect("the failed edits read"),
            vec![FailedEdit {
                path: recorded_path(&path).expect("a test path"),
                tool_call_id: tool_call(),
            }]
        );
    }

    fn an_existing_file(folder: &Path) -> PathBuf {
        let path = folder.join("file");
        fs::write(&path, b"abc").expect("the file is written");
        path
    }

    fn a_relative_path(_folder: &Path) -> PathBuf {
        PathBuf::from("file")
    }

    // Kills a row written against a missing checkpoint, the copies folder made before the read,
    // and a relative path recorded: past the guard, it reaches the copy and writes `created`.
    #[rstest]
    #[case::a_session_with_no_checkpoint(false, an_existing_file)]
    #[case::a_relative_path(true, a_relative_path)]
    #[tokio::test]
    async fn an_edit_that_cannot_be_recorded_writes_nothing(
        #[case] is_checkpointed: bool,
        #[case] edited: fn(&Path) -> PathBuf,
    ) {
        let edits = Edits::new().await;
        if is_checkpointed {
            edits.fixture.record(0, &[]).await;
        }
        let folder = tempfile::tempdir().expect("a folder");
        let path = edited(folder.path());

        edits.keep(&path).await;

        assert_eq!(edits.versions(), Vec::new());
        assert!(
            !edits
                .storage_folder()
                .try_exists()
                .expect("the storage folder is looked for"),
            "no copies folder is made"
        );
    }
}
