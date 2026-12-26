//! Each edit tool call keeps the file as it stood before that write, including repeated edits
//! under the same checkpoint. A failed copy is recorded against the call that requested it.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::port::edit_checkpoint::{
    AdmittedEdit, EditCapture, EditCheckpoint, EditCheckpointRequest, EditReceipt,
};
use sidekicks_std::keyed_lock::read_write::KeyReadHold;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, DatabaseReadPool};
use sidekicks_store::database::stored_column::returned_integer;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::turn_snapshot::folder_work::{CaptureHold, OwnerFolderWork};
use tokio::task::JoinError;

use self::admission::Selection;
use crate::checkpoints::copies::{
    COPIES_LOCK, CopyStore, FileCopyError, FileCopyOutcome, mark_unnamed_keep_session,
};
use crate::checkpoints::schema::{CheckpointVersionContent, CheckpointVersionLeg, NotKeptReason};
use crate::checkpoints::shadows::recorded_path;
use crate::checkpoints::store::{CheckpointVersion, insert_version_statement};
use crate::run::checkout::RunCheckout;

mod admission;
mod receipt;

/// Session state, newest checkpoint, caller, runs, checkout, native helper and managed folder.
#[cfg(test)]
const EDIT_CHECKPOINTS_STATEMENT_CAPACITY: usize = 7;

/// Why the checkpoint an edit falls under could not be read; that edit is not recorded.
#[derive(Debug, thiserror::Error)]
enum EditCheckpointReadError {
    /// The read pool did not run the read.
    #[error("the read pool did not run the edit's read")]
    Pool(#[from] DatabaseReadError),
    /// SQLite refused a read, or a stored column does not read as its type.
    #[error("the newest checkpoint could not be read")]
    Read(#[from] rusqlite::Error),
}

/// Why an edit's copy, or the real path of its folder, could not be kept; the edit is recorded as
/// failed.
#[derive(Debug, thiserror::Error)]
enum EditCopyError {
    #[error("the file is outside the executing checkout")]
    Outside,
    #[error("the edit's checkout could not be verified")]
    Admission(#[from] io::Error),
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

// The blocking copy can outlive a canceled edit. It keeps its share of the lock and marks
// anything left unnamed for the next sweep, even if the caller has stopped waiting.
struct PendingCopy {
    _hold: KeyReadHold<'static, SessionId>,
    unnamed: Option<SessionId>,
}

impl PendingCopy {
    fn new(
        hold: KeyReadHold<'static, SessionId>,
        copied: &FileCopyOutcome,
        session_id: SessionId,
    ) -> Self {
        Self {
            _hold: hold,
            unnamed: matches!(copied, FileCopyOutcome::Copied { .. }).then_some(session_id),
        }
    }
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
    git: GitRunner,
    /// The paths shared with file triggers, including repeat edits in one turn.
    pub file_writes: sidekicks_workflow::engine::files::WorkflowFileWrites,
    /// The pool for the session's checkpoint and checkout.
    reads: Arc<DatabaseReadPool>,
    read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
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
        git: GitRunner,
        reads: Arc<DatabaseReadPool>,
        read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
        writer: Arc<DatabaseWriter>,
        data_folder: PathBuf,
        folder_work: OwnerFolderWork,
    ) -> Self {
        Self {
            git,
            file_writes: sidekicks_workflow::engine::files::WorkflowFileWrites::default(),
            reads,
            read_damaged_from_sequence,
            writer,
            data_folder,
            folder_work,
        }
    }

    // Keep every edit's own before-image. Undo selects the first one but checks
    // continuity through later writes, including a failed capture of the same path.
    async fn record(
        &self,
        selected: Arc<Selection>,
        capture: EditCapture,
        hold: Arc<CaptureHold>,
    ) -> Option<EditReceipt> {
        let request = &selected.request;
        let session_id = request.session_id;
        let tool_call_id = &request.tool_call_id;
        let keep = matches!(capture, EditCapture::Keep { .. });
        let (path, copy_source, checkout) = match capture {
            EditCapture::Keep { path, copy_source } => {
                (path, copy_source, selected.checkout(self).await)
            }
            EditCapture::Uncovered => (request.path.clone(), None, None),
        };
        let checkpoint_id = &selected.point;
        let tool_call = tool_call_id.as_ref().map(ToolCallId::as_str);
        // A relative path would be opened against the daemon's own folder, and an undo would
        // remove it there.
        let Some(edited) = EditedPath::of(&path, request.distribution.is_some()) else {
            tracing::warn!(
                %session_id,
                tool_call_id = tool_call,
                path = %path.display(),
                "an edit's path is not absolute or no row can hold it, so the edit was not recorded"
            );
            return None;
        };
        let root = path.as_os_str() == request.path.as_os_str();
        if let Some(run_id) = selected.caller
            && (!root || selected.root_noted.set(()).is_ok())
            && let Err(error) = self.file_writes.agent_edit(run_id, path.clone()).await
        {
            tracing::warn!(
                %session_id,
                error = &*error as &(dyn Error + 'static),
                "could not record the edit for workflow review"
            );
        }
        let mut pending = None;
        let mut admission = None;
        let (content, parent_real_path) = if let Some(checkout) = checkout {
            let capture = async {
                let mut held = receipt::Admission::read(
                    &self.git,
                    checkout.clone(),
                    &path,
                    copy_source.as_deref(),
                )
                .await?;
                let (copied, parent) = self
                    .keep(
                        session_id,
                        &path,
                        &held.checkout,
                        &mut pending,
                        Arc::clone(&hold),
                    )
                    .await?;
                if let FileCopyOutcome::Gone { creation_mode } = &copied {
                    held.creation_mode = *creation_mode;
                }
                let content = content_of(copied);
                admission = Some(held);
                Ok::<_, EditCopyError>((content, parent))
            };
            capture.await.unwrap_or_else(|error| {
                tracing::warn!(
                    %session_id,
                    tool_call_id = tool_call,
                    path = %path.display(),
                    error = &error as &(dyn Error + 'static),
                    "an edit's file could not be kept, so the edit is recorded as failed"
                );
                (failed_copy(), edited.recorded_parent)
            })
        } else {
            // No file-system work after the driver's deadline or without an admission.
            (failed_copy(), edited.recorded_parent)
        };
        let version = CheckpointVersion {
            path: edited.recorded,
            leg: CheckpointVersionLeg::Edit,
            content,
            parent_real_path,
            window_id: None,
            tool_call_id: tool_call_id.clone(),
        };
        let mut insert = insert_version_statement(checkpoint_id, &version);
        insert.sql.to_mut().push_str(" RETURNING sequence");
        // The writer enqueues the statement on its first poll. Canceling
        // this wait cannot withdraw it, and only a receipt can verify it.
        if root && selected.root_submitted.set(()).is_err() {
            return None;
        }
        let written = self.writer.write(vec![insert]).await;
        if written.is_ok()
            && matches!(version.content, CheckpointVersionContent::Copy { .. })
            && let Some(pending) = &mut pending
        {
            pending.unnamed = None;
        }
        let results = written
            .inspect_err(|error| {
                tracing::error!(
                    %session_id,
                    tool_call_id = tool_call,
                    path = %path.display(),
                    error = error as &(dyn Error + 'static),
                    "an edit's version could not be written, so the edit was not recorded"
                );
            })
            .ok()?;
        let sequence = returned_integer(&results[0].rows[0], 0)
            .expect("each committed version returns one integer sequence");
        // A staged call can withdraw only its own provisional row, even when
        // its copy failed. No receipt can upgrade an uncovered operation.
        (keep && selected.caller.is_some())
            .then(|| receipt::for_version(self, &selected, sequence, version, admission))
    }

    async fn keep(
        &self,
        session_id: SessionId,
        path: &Path,
        checkout: &RunCheckout,
        pending: &mut Option<PendingCopy>,
        capture: Arc<CaptureHold>,
    ) -> Result<(FileCopyOutcome, FilesystemPath), EditCopyError> {
        let hold = COPIES_LOCK.read(session_id).await;
        let path = path.to_path_buf();
        let source = checkout.source.clone();
        let (parent, copied, guard) = if let Some(distribution) =
            sidekicks_workspace::wsl::distribution_place(checkout.place.as_ref())
        {
            let distribution = distribution.clone();
            let git = self.git.clone();
            self.folder_work
                .finish_capture(capture, async move {
                    let (parent, copied) = CopyStore::keep_in_distribution(
                        git.spawner(),
                        &distribution,
                        session_id,
                        &path,
                        &source,
                    )
                    .await
                    .map_err(FileCopyError::Io)?;
                    let guard = PendingCopy::new(hold, &copied, session_id);
                    Ok::<_, EditCopyError>((parent, copied, guard))
                })
                .await
                .map_err(FileCopyError::Io)??
        } else {
            let owner_folder = session_storage_folder(&self.data_folder, &session_id);
            self.folder_work
                .run_blocking(move || {
                    let _capture = capture;
                    let copies = CopyStore::open(&owner_folder).map_err(EditCopyError::Folder)?;
                    let (parent, copied) = copies.keep_file_copy(&source, &path)?;
                    let guard = PendingCopy::new(hold, &copied, session_id);
                    Ok::<_, EditCopyError>((parent, copied, guard))
                })
                .await
                .map_err(EditCopyError::Unfinished)??
        };
        *pending = Some(guard);
        Ok((
            copied,
            recorded_path(&parent).map_err(EditCopyError::ParentRealPath)?,
        ))
    }
}

impl EditCheckpoint for EditCheckpoints {
    fn admit(&self, request: EditCheckpointRequest) -> BoxFuture<'_, Option<AdmittedEdit<'_>>> {
        Box::pin(async move {
            let session_id = request.session_id;
            let hold = CaptureHold::session(&self.reads, &self.data_folder, session_id)
                .await
                .inspect_err(|error| {
                    tracing::warn!(
                        %session_id,
                        error=error as &(dyn Error + 'static),
                        "could not admit an edit capture"
                    );
                })
                .ok()?;
            let selected = self
                .select(request)
                .await
                .inspect_err(|error| {
                    tracing::error!(
                        %session_id,
                        error = error as &(dyn Error + 'static),
                        "the edit's checkpoint could not be read"
                    );
                })
                .ok()??;
            let selected = Arc::new(selected);
            let walk = Arc::clone(&selected);
            Some(AdmittedEdit {
                source: Box::pin(async move {
                    walk.checkout(self)
                        .await
                        .map(|checkout| checkout.source.clone())
                }),
                record: Box::new(move |capture| {
                    Box::pin(self.record(Arc::clone(&selected), capture, Arc::clone(&hold)))
                }),
            })
        })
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
            mode,
        },
        FileCopyOutcome::Gone { .. } => CheckpointVersionContent::Created,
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
struct EditedPath {
    /// The path as its row records it.
    recorded: FilesystemPath,
    /// Its lexical parent as a row records it, where the parent's real path is not named.
    recorded_parent: FilesystemPath,
}

impl EditedPath {
    // `None` where `path` is not absolute, has no file name, or no row can hold it.
    fn of(path: &Path, guest: bool) -> Option<Self> {
        let parent = if guest {
            if !path.to_str()?.starts_with('/') {
                return None;
            }
            // The host cannot interpret a guest's literal backslashes.
            let (folder, name) = path.to_str()?.rsplit_once('/')?;
            if matches!(name, "" | "." | "..") {
                return None;
            }
            Path::new(if folder.is_empty() { "/" } else { folder })
        } else {
            if !path.is_absolute() || path.file_name().is_none() {
                return None;
            }
            path.parent()?
        };
        Some(Self {
            recorded: recorded_path(path).ok()?,
            recorded_parent: recorded_path(parent).ok()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use rstest::rstest;
    use sidekicks_contracts::provider::tool_call::ToolCallId;
    use sidekicks_platforms::{is_superuser, make_unreadable, real_path};
    use sidekicks_provider::port::edit_checkpoint::{
        EditCaller, EditCapture, EditCheckpoint as _, EditCheckpointRequest,
    };
    use sidekicks_store::data_folder::session_storage_folder;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_workspace::git::turn_snapshot::folder_work::OwnerFolderWork;

    use super::{EDIT_CHECKPOINTS_STATEMENT_CAPACITY, EditCheckpoints};
    use crate::checkpoints::command_windows::test_fixture::Fixture;
    use crate::checkpoints::schema::{
        CheckpointVersionContent, CheckpointVersionLeg, NotKeptReason,
    };
    use crate::checkpoints::shadows::recorded_path;
    use crate::checkpoints::store::{
        CheckpointVersion, FailedEdit, failed_edits, newest_checkpoint,
    };

    /// A checkpoint database, the service over it, and the data folder its copies go in.
    struct Edits {
        fixture: Fixture,
        service: EditCheckpoints,
    }

    impl Edits {
        async fn new(checkpointed: bool) -> Self {
            let fixture = if checkpointed {
                Fixture::with_repository(&[]).await
            } else {
                let root = tempfile::tempdir().expect("a data folder");
                let checkout = root.path().to_path_buf();
                Fixture::open(
                    root,
                    sidekicks_workspace::git::process::test_git_runner(),
                    checkout,
                )
                .await
            };
            let reads = Arc::new(DatabaseReadPool::new(
                fixture.database.path(),
                EDIT_CHECKPOINTS_STATEMENT_CAPACITY,
            ));
            let service = EditCheckpoints::new(
                sidekicks_workspace::git::process::test_git_runner(),
                reads,
                Arc::new(|_| None),
                Arc::clone(&fixture.log.writer),
                fixture.data_folder.clone(),
                OwnerFolderWork::default(),
            );
            Self { fixture, service }
        }

        /// Keeps `path` before an edit by the test's tool call.
        async fn keep(&self, path: &Path) {
            if let Some(edit) = self
                .service
                .admit(EditCheckpointRequest {
                    session_id: self.fixture.session_id,
                    path: path.to_path_buf(),
                    caller: EditCaller::Session,
                    distribution: None,
                    tool_call_id: Some(tool_call()),
                })
                .await
            {
                drop(
                    (edit.record)(EditCapture::Keep {
                        path: path.into(),
                        copy_source: None,
                    })
                    .await,
                );
            }
        }

        /// The session's storage folder, which the copies folder is made in.
        fn storage_folder(&self) -> PathBuf {
            session_storage_folder(&self.fixture.data_folder, &self.fixture.session_id)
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
        let edits = Edits::new(true).await;
        let folder_real = real_path(&edits.fixture.checkout).expect("the folder resolves");
        let path = folder_real.join("file");
        fs::write(&path, b"abc").expect("the file is written");
        let _unreadable = make_unreadable(&path).expect("the file is made unreadable");

        edits.keep(&path).await;

        let reader = edits.fixture.database.reader();
        let point = newest_checkpoint(&reader, edits.fixture.session_id)
            .expect("the checkpoint reads")
            .expect("the checkpoint exists")
            .checkpoint;
        let failed = CheckpointVersionContent::NotKept {
            reason: NotKeptReason::Failed,
        };
        assert_eq!(
            edits.fixture.versions(),
            vec![edit_version(&path, failed, &folder_real)]
        );
        assert_eq!(
            failed_edits(&reader, edits.fixture.session_id, &point, &[],)
                .expect("the failed edits read"),
            vec![FailedEdit {
                path: recorded_path(&path).expect("a test path"),
                tool_call_id: Some(tool_call()),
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
        let edits = Edits::new(is_checkpointed).await;
        let path = edited(&edits.fixture.checkout);

        edits.keep(&path).await;

        assert_eq!(edits.fixture.versions(), Vec::new());
        assert!(
            !edits
                .storage_folder()
                .try_exists()
                .expect("the storage folder is looked for"),
            "no copies folder is made"
        );
    }
}
