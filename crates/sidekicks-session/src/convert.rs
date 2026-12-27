//! Converting a chat to a project in place. The typed folder, read in the chat's place, is attached
//! as a project (a `/mnt/<drive>` path on a chat on Windows attaches the drive path it names), or
//! the project already holding it found, and the conversion recorded under the request's
//! idempotency key; the chat's files are copied into the working tree the folder sits in without
//! replacing anything the repository holds, each outcome recorded as it lands; the session binds to
//! that working tree; and `session.converted` makes it a project. A conversion that stopped part
//! way resumes from its records, and the files not copied are read back page by page. The session
//! keeps its id and transcript, and its managed workspace stays with its history.
//!
//! - A convert holds its key's lock, then the session's transition lock, for its whole run, so a
//!   second session sees the first's conversion under one key and is refused before it attaches.
//! - A failure after the attach answers `session.conversion.incomplete`, naming what was done.

use std::borrow::Cow;
use std::collections::HashSet;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::folders::RepoMountAttachRequest;
use sidekicks_contracts::repo::mount::{ExecutionMode, RepoMountId};
use sidekicks_contracts::repo::workspace::WorkspaceBindRequest;
use sidekicks_contracts::session::convert::{
    SessionConversionIncompleteDetails, SessionConversionRefusedDetails,
    SessionConversionRefusedReason, SessionConvertRequest, SessionConvertResponse,
    SessionConvertedPayload,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{SessionShape, SessionState};
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::{PathRules, distribution_of, drive_path_of};
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::schema::session_directory::ConvertedFileOutcome;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{
    closed_word, place_column, safe_int_column, text_column,
};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventAppender, SessionEventDraft, SessionEventDraftError,
    SessionEventLinkage,
};
use sidekicks_workspace::execution_root::SessionStartCapture;
use sidekicks_workspace::git::turn_snapshot::source::SessionStart;
use sidekicks_workspace::project::service::{ProjectService, ProjectServiceError};
use sidekicks_workspace::repo::mount::service::{RepoMountService, RepoMountServiceError};
use sidekicks_workspace::service::{WorkspaceService, WorkspaceServiceError};

use crate::changes::{SessionChanges, refuse_provisioning_session, refuse_unchangeable_session};
use crate::convert::copy::{ConversionFolders, FolderIdentities};
use crate::convert::distribution::Conversion;
use crate::directory::lookups::ENDED_SESSION_STATES_SQL;

mod copy;
pub mod distribution;
mod skipped_files;
mod staging;

/// The statements the conversion's reads keep prepared on each read connection: the session's
/// facts, the conversion a key runs under, a session's stopped conversion, every stopped
/// conversion, the files a conversion dealt with, its counts, a page of its skipped files and
/// whether the session exists, plus the preserved version of a skipped file.
pub const SESSION_CONVERSION_STATEMENT_CAPACITY: usize = 9;

const SELECT_SESSION_FACTS_SQL: &str =
    "SELECT shape, state, place FROM sessions WHERE id = @session_id";

// The conversion this key runs under, of whichever session, with its counts once its
// `session.converted` has landed.
static SELECT_CONVERSION_BY_KEY_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT request.session_id,
        json_extract(event.payload, '$.copiedCount'),
        json_extract(event.payload, '$.skippedCount')
   FROM session_convert_requests AS request
   LEFT JOIN session_events AS event
     ON event.session_id = request.session_id AND event.type = '{converted}'
  WHERE request.client_idempotency_key = @key",
        converted = SessionEventType::SessionConverted.as_str(),
    )
});

// A chat's conversion, with the working tree it copies into; only one without its
// `session.converted` is ever read, since a converted session is no chat.
const SELECT_CONVERSION_SQL: &str = "SELECT repo_mount_id, working_tree, folders, pending_copies
   FROM session_convert_requests WHERE session_id = @session_id";

// Only interrupted batches need recovery at startup. The actual claim is read under the lock.
static SELECT_STOPPED_CONVERSIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT request.session_id, session.place
   FROM session_convert_requests AS request
   JOIN sessions AS session ON session.id=request.session_id
  WHERE request.pending_copies IS NOT NULL
    AND NOT EXISTS (SELECT 1 FROM session_events AS event
                     WHERE event.session_id = request.session_id AND event.type = '{converted}')
  ORDER BY request.session_id",
        converted = SessionEventType::SessionConverted.as_str(),
    )
});

const SELECT_FILES_DEALT_WITH_SQL: &str =
    "SELECT path_key FROM session_convert_files WHERE session_id = @session_id";

static SELECT_FILE_COUNTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT count(*) FILTER (WHERE outcome = '{copied}'),
        count(*) FILTER (WHERE outcome <> '{copied}')
   FROM session_convert_files WHERE session_id = @session_id",
        copied = <&'static str>::from(ConvertedFileOutcome::Copied),
    )
});

const RECORD_CONVERSION_SQL: &str = "INSERT INTO session_convert_requests
  (client_idempotency_key, session_id, repo_mount_id, working_tree, folders)
  VALUES (@key, @session_id, @repo_mount_id, @working_tree, @folders)";

// The request resuming a conversion takes it over: its key answers the conversion from here on, on
// the mount the folder is attached as now.
const TAKE_OVER_CONVERSION_SQL: &str = "UPDATE session_convert_requests
  SET client_idempotency_key = @key, repo_mount_id = @repo_mount_id
  WHERE session_id = @session_id";

// Holds only while the session is still a chat that takes changes, inside the write that makes it
// a project.
static OPEN_CHAT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM sessions
  WHERE id = @session_id AND shape = '{chat}' AND state NOT IN ({ended})",
        chat = <&'static str>::from(SessionShape::Chat),
        ended = ENDED_SESSION_STATES_SQL.as_str(),
    )
});

// The open-chat guard is the first statement of `session.converted`'s write.
const OPEN_CHAT_GUARD_INDEX: usize = 0;

// The converted session's create record names the project its folder is attached as, so a read
// of the session's project finds it once the session no longer works there.
const RECORD_CONVERTED_PROJECT_SQL: &str = "UPDATE session_create_requests
  SET project_id = (SELECT project_id FROM repo_mounts WHERE id = @repo_mount_id)
  WHERE session_id = @session_id";

/// What converting a chat reads, locks, attaches, binds and appends through.
pub struct SessionConversionDeps {
    /// The read pool, sized with [`SESSION_CONVERSION_STATEMENT_CAPACITY`].
    pub reads: Arc<DatabaseReadPool>,
    /// The writer the conversion and each file's outcome are recorded through.
    pub writer: Arc<DatabaseWriter>,
    /// The append path `session.converted` goes through.
    pub appender: SessionEventAppender,
    /// The owner of the session-wide transition lock a conversion holds for its whole run.
    pub changes: Arc<SessionChanges>,
    /// Resolves the typed folder, and knows where the chat's managed workspace is.
    pub mounts: Arc<RepoMountService>,
    /// Attaches the typed folder as a project, or finds the project already holding it.
    pub projects: Arc<ProjectService>,
    /// Binds the session to the working tree its files were copied into.
    pub workspaces: Arc<WorkspaceService>,
    /// Records a project's starting files before copying anything into it.
    pub captures: Arc<dyn SessionStartCapture>,
}

/// Turns chats into projects in place and reads back the files a conversion did not copy. See the
/// module doc.
pub struct SessionConversion {
    reads: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    appender: SessionEventAppender,
    changes: Arc<SessionChanges>,
    mounts: Arc<RepoMountService>,
    projects: Arc<ProjectService>,
    workspaces: Arc<WorkspaceService>,
    captures: Arc<dyn SessionStartCapture>,
    // Serializes converts that carry one key across sessions; always taken before the session's
    // transition lock.
    key_lock: KeyedLock<ClientUuid>,
}

/// Why a conversion, a read of its skipped files or the removal of stopped copies failed.
#[derive(Debug, thiserror::Error)]
pub enum SessionConversionError {
    /// A refusal sent with its code before anything was attached: `session.notFound`,
    /// `session.alreadyClosed`, `session.changeRefused`, `session.conversion.refused` or
    /// `repoMount.rootResolutionFailed`.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The typed folder could not be resolved, or the chat's workspace read.
    #[error(transparent)]
    Mount(#[from] RepoMountServiceError),
    /// The typed folder's attach was refused or failed; nothing was attached.
    #[error(transparent)]
    Project(#[from] ProjectServiceError),
    /// The conversion stopped after the repository was attached; the session is still a chat.
    #[error(
        "converting session {} stopped after its repository was attached as mount {}",
        details.session_id,
        details.repo_mount_id
    )]
    Incomplete {
        /// What was done.
        details: Box<SessionConversionIncompleteDetails>,
        /// Why it stopped.
        #[source]
        cause: Box<SessionConversionError>,
    },
    /// The database could not be read.
    #[error("the conversion's rows could not be read")]
    Read(#[from] DatabaseReadError),
    /// A stored row could not be read into its typed facts.
    #[error("a conversion's row could not be read")]
    Row(#[from] rusqlite::Error),
    /// A record of the conversion could not be written.
    #[error("the conversion's record could not be written")]
    Write(#[from] WriteError),
    /// The session could not be bound to the working tree.
    #[error(transparent)]
    Workspace(#[from] WorkspaceServiceError),
    /// `session.converted` broke a check of its type.
    #[error("the session's conversion could not be drafted")]
    Draft(#[from] SessionEventDraftError),
    /// `session.converted` was not kept.
    #[error("the session's conversion could not be recorded")]
    Append(#[from] SessionEventAppendError),
    /// The session stopped being an open chat while it converted.
    #[error("session {session_id} stopped being an open chat while it converted")]
    NoLongerOpenChat {
        /// The session.
        session_id: SessionId,
    },
    /// The project's files could not be saved before the copy.
    #[error("the project folder could not be captured")]
    Capture(#[source] io::Error),
    /// A file or folder of the copy could not be read or written.
    #[error("a file of the chat's workspace could not be copied")]
    File(#[source] io::Error),
    /// One or more stopped conversions' copies could not be removed; every other was.
    #[error(transparent)]
    StoppedCopies(#[from] SettleFailures<StoppedCopyFailure>),
}

/// One stopped conversion whose leftover copy could not be removed.
#[derive(Debug, thiserror::Error)]
#[error("the copy session {session_id}'s stopped conversion left could not be removed")]
pub struct StoppedCopyFailure {
    /// The session.
    pub session_id: SessionId,
    /// Why.
    #[source]
    pub failure: Box<SessionConversionError>,
}

impl From<SessionConversionError> for HandlerError {
    /// A refusal answers its code, a folder's refusal as the mounts and the projects answer it,
    /// and a conversion stopped part way `session.conversion.incomplete`; anything else is a fault
    /// in the daemon.
    fn from(error: SessionConversionError) -> Self {
        match error {
            SessionConversionError::Refused(refusal) => Self::Refused(refusal),
            SessionConversionError::Mount(RepoMountServiceError::Refused(refusal)) => {
                Self::Refused(refusal.into())
            }
            SessionConversionError::Project(project) => project.into(),
            SessionConversionError::Incomplete { details, cause } => {
                Self::Refused(conversion_incomplete(&details).with_source(cause))
            }
            fault @ (SessionConversionError::Mount(_)
            | SessionConversionError::Read(_)
            | SessionConversionError::Row(_)
            | SessionConversionError::Write(_)
            | SessionConversionError::Workspace(_)
            | SessionConversionError::Draft(_)
            | SessionConversionError::Append(_)
            | SessionConversionError::NoLongerOpenChat { .. }
            | SessionConversionError::Capture(_)
            | SessionConversionError::File(_)
            | SessionConversionError::StoppedCopies(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

/// A chat's stored facts a convert decides from.
struct ChatFacts {
    shape: SessionShape,
    state: SessionState,
    place: Option<Place>,
}

/// A chat's recorded conversion.
struct RecordedConversion {
    repo_mount_id: RepoMountId,
    working_tree: PathBuf,
    folders: FolderIdentities,
    pending: Option<String>,
}

/// The conversion a key runs under: its session, and its counts once it landed.
struct KeyedConversion {
    session_id: SessionId,
    counts: Option<SessionConvertResponse>,
}

impl SessionConversion {
    /// The conversion over `deps`.
    pub fn new(deps: SessionConversionDeps) -> Self {
        Self {
            reads: deps.reads,
            writer: deps.writer,
            appender: deps.appender,
            changes: deps.changes,
            mounts: deps.mounts,
            projects: deps.projects,
            workspaces: deps.workspaces,
            captures: deps.captures,
            key_lock: KeyedLock::new(),
        }
    }

    /// `session.convert`: converts the chat into the repository at `request.path`, read in the
    /// chat's place (a `/mnt/<drive>` path on a chat on Windows is the drive path it names), and
    /// answers what was and was not copied. A key that already converted this session answers that
    /// conversion's counts and copies nothing; a conversion that stopped part way resumes under
    /// the request's key when the path names the folder it copies into, its counts the whole
    /// conversion's. Refuses, before anything is attached, as [`SessionConversionError::Refused`]
    /// names, and as the attach refuses; a failure after the attach answers
    /// [`SessionConversionError::Incomplete`].
    pub async fn convert(
        &self,
        request: &SessionConvertRequest,
    ) -> Result<SessionConvertResponse, SessionConversionError> {
        let _key_hold = self
            .key_lock
            .acquire(request.client_idempotency_key.clone())
            .await;
        let session_hold = self
            .changes
            .transition_lock()
            .acquire(request.session_id)
            .await;
        self.convert_held(&session_hold, request).await
    }

    async fn convert_held(
        &self,
        session_hold: &KeyHold<'_, SessionId>,
        request: &SessionConvertRequest,
    ) -> Result<SessionConvertResponse, SessionConversionError> {
        let session_id = *session_hold.key();
        if let Some(keyed) = self
            .read_conversion_by_key(request.client_idempotency_key.clone())
            .await?
        {
            if keyed.session_id != session_id {
                return Err(conversion_refused(
                    "This idempotency key belongs to another session's conversion.",
                    refused_for(SessionConversionRefusedReason::IdempotencyKeyReused),
                )
                .into());
            }
            if let Some(counts) = keyed.counts {
                return Ok(counts);
            }
        }
        let facts = self.require_open_chat(session_id).await?;
        let Some(workspace_root) = self.mounts.read_managed_root(session_id).await? else {
            return Err(conversion_refused(
                "The chat has no managed workspace to convert.",
                refused_for(SessionConversionRefusedReason::NoManagedWorkspace),
            )
            .into());
        };
        let Some(local_path) = path_in_place(&request.path, facts.place.as_ref()) else {
            return Err(conversion_refused(
                "The chat's project folder must be in the chat's own place.",
                SessionConversionRefusedDetails {
                    place: facts.place,
                    ..refused_for(SessionConversionRefusedReason::FolderInAnotherPlace)
                },
            )
            .into());
        };
        let attach = RepoMountAttachRequest {
            local_path,
            place: match &facts.place {
                Some(Place::Wsl(place)) => Some(place.clone()),
                _ => None,
            },
        };
        // Copy and bind to the same resolved folder, including a linked checkout or plain folder.
        let resolved = self.mounts.resolve_folder(&attach).await?;
        if resolved.place != facts.place {
            return Err(conversion_refused(
                "The chat's project folder must be in the chat's own place.",
                SessionConversionRefusedDetails {
                    place: facts.place,
                    ..refused_for(SessionConversionRefusedReason::FolderInAnotherPlace)
                },
            )
            .into());
        }
        let stopped = self.read_conversion(session_id).await?;
        let selection = Conversion::select(
            self.mounts.spawner(),
            facts.place.as_ref(),
            ConversionFolders {
                session_id,
                workspace_root,
                working_tree: resolved.working_tree_root.clone(),
            },
        )
        .await?;
        if let Some(stopped) = &stopped
            && (resolved.working_tree_root != stopped.working_tree
                || selection.folders.identities != stopped.folders)
        {
            return Err(conversion_refused(
                "The chat's conversion into another folder stopped part way.",
                SessionConversionRefusedDetails {
                    repo_mount_id: Some(stopped.repo_mount_id),
                    ..refused_for(SessionConversionRefusedReason::ConversionUnfinished)
                },
            )
            .into());
        }
        let mount = self
            .projects
            .attach_or_find_resolved(&resolved)
            .await?
            .mount;
        let repo_mount_id = mount.repo_mount_id;
        let mut is_bound = false;
        let converted = self
            .convert_attached(request, selection, repo_mount_id, stopped, &mut is_bound)
            .await;
        match converted {
            Ok(counts) => Ok(counts),
            Err(cause) => Err(self
                .incomplete(session_id, repo_mount_id, is_bound, cause)
                .await),
        }
    }

    // Everything after the attach: the record, the copy, the bind and `session.converted`.
    async fn convert_attached(
        &self,
        request: &SessionConvertRequest,
        selection: Conversion,
        repo_mount_id: RepoMountId,
        stopped: Option<RecordedConversion>,
        is_bound: &mut bool,
    ) -> Result<SessionConvertResponse, SessionConversionError> {
        let session_id = selection.folders.paths.session_id;
        let working_tree = selection.folders.paths.working_tree.clone();
        let record = conversion_record_statement(
            &request.client_idempotency_key,
            session_id,
            repo_mount_id,
            &working_tree,
            selection.folders.identities,
            stopped.is_some(),
        );
        self.writer.write(vec![record]).await?;
        let dealt_with = self.read_files_dealt_with(session_id).await?;
        self.captures
            .capture_session_start(
                session_id,
                repo_mount_id,
                SessionStart::Conversion(working_tree.clone()),
            )
            .await
            .map_err(SessionConversionError::Capture)?;
        selection
            .run(
                stopped.and_then(|record| record.pending),
                Some(dealt_with),
                &self.writer,
            )
            .await?;
        self.workspaces
            .bind(&WorkspaceBindRequest {
                session_id,
                repo_mount_id,
                execution_mode: ExecutionMode::BoundRoot,
                directory: Some(
                    FilesystemPath::new(working_tree.to_string_lossy().into_owned())
                        .map_err(|error| SessionConversionError::File(io::Error::other(error)))?,
                ),
            })
            .await?;
        *is_bound = true;
        let counts = self.read_file_counts(session_id).await?;
        self.append_converted(SessionConvertedPayload {
            session_id,
            repo_mount_id,
            copied_count: counts.copied_count,
            skipped_count: counts.skipped_count,
            note: self
                .conversion_note(session_id, counts.skipped_count.get())
                .await?,
        })
        .await?;
        Ok(counts)
    }

    // `cause` as `session.conversion.incomplete`, with every copy recorded so far counted; a
    // failed count read is answered in its place, the stop's cause logged.
    async fn incomplete(
        &self,
        session_id: SessionId,
        repo_mount_id: RepoMountId,
        is_bound: bool,
        cause: SessionConversionError,
    ) -> SessionConversionError {
        match self.read_file_counts(session_id).await {
            Ok(counts) => SessionConversionError::Incomplete {
                details: Box::new(SessionConversionIncompleteDetails {
                    session_id,
                    repo_mount_id,
                    copied_count: counts.copied_count,
                    skipped_count: counts.skipped_count,
                    is_bound,
                }),
                cause: Box::new(cause),
            },
            Err(count_failure) => {
                tracing::warn!(
                    error = &cause as &(dyn Error + 'static),
                    session_id = session_id.text().as_str(),
                    "a conversion stopped part way, and its counts could not be read"
                );
                count_failure
            }
        }
    }

    /// Settle the interrupted copies at startup under each session's transition lock.
    /// Report every conversion whose published files or temporary names could not be verified.
    pub async fn remove_stopped_copies(&self) -> Result<(), SessionConversionError> {
        let mut outcomes = Vec::new();
        for (session_id, place) in self.read_stopped_conversions().await? {
            let _session_hold = self.changes.transition_lock().acquire(session_id).await;
            let removed = self
                .remove_stopped_copy_of(session_id, place.as_ref())
                .await;
            outcomes.push(removed.map_err(|failure| StoppedCopyFailure {
                session_id,
                failure: Box::new(failure),
            }));
        }
        settle_all(outcomes, "removing the copies stopped conversions left")?;
        Ok(())
    }

    async fn remove_stopped_copy_of(
        &self,
        session_id: SessionId,
        place: Option<&Place>,
    ) -> Result<(), SessionConversionError> {
        // A retry could have settled this batch while startup waited for the lock.
        let Some(stopped) = self.read_conversion(session_id).await? else {
            return Ok(());
        };
        let Some(pending) = stopped.pending else {
            return Ok(());
        };
        let workspace_root = self
            .mounts
            .read_managed_root(session_id)
            .await?
            .ok_or_else(|| SessionConversionError::File(io::ErrorKind::NotFound.into()))?;
        let folders = ConversionFolders {
            session_id,
            workspace_root,
            working_tree: stopped.working_tree,
        };
        let selection = Conversion::select(self.mounts.spawner(), place, folders).await?;
        if selection.folders.identities != stopped.folders {
            return Err(SessionConversionError::File(
                io::ErrorKind::InvalidData.into(),
            ));
        }
        selection.run(Some(pending), None, &self.writer).await
    }

    // The session's facts when it is an open chat; refuses `session.notFound`, a closed, purging
    // or provisioning session as the session changes refuse it, and a session that is no chat.
    async fn require_open_chat(
        &self,
        session_id: SessionId,
    ) -> Result<ChatFacts, SessionConversionError> {
        let facts = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_session_facts(connection, session_id)
            })
            .await?;
        let Some(facts) = facts else {
            return Err(session_not_found(&session_id).into());
        };
        refuse_unchangeable_session(&session_id, facts.state)?;
        refuse_provisioning_session(&session_id, facts.state)?;
        if facts.shape != SessionShape::Chat {
            return Err(conversion_refused(
                "Only a chat converts to a project.",
                SessionConversionRefusedDetails {
                    reason: None,
                    repo_mount_id: None,
                    place: None,
                },
            )
            .into());
        }
        Ok(facts)
    }

    async fn read_conversion_by_key(
        &self,
        key: ClientUuid,
    ) -> Result<Option<KeyedConversion>, SessionConversionError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(&SELECT_CONVERSION_BY_KEY_SQL)?
                    .query_row(named_params! { "@key": key.as_str() }, |row| {
                        let counts = if row.get_ref(1)?.data_type() == rusqlite::types::Type::Null {
                            None
                        } else {
                            Some(SessionConvertResponse {
                                copied_count: safe_int_column::<0>(row, 1)?,
                                skipped_count: safe_int_column::<0>(row, 2)?,
                            })
                        };
                        Ok(KeyedConversion {
                            session_id: text_column(row, 0, |text| SessionId::new(&text))?,
                            counts,
                        })
                    })
                    .optional()?)
            })
            .await
    }

    async fn read_conversion(
        &self,
        session_id: SessionId,
    ) -> Result<Option<RecordedConversion>, SessionConversionError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(SELECT_CONVERSION_SQL)?
                    .query_row(
                        named_params! { "@session_id": session_id.text().as_str() },
                        |row| {
                            Ok(RecordedConversion {
                                repo_mount_id: text_column(row, 0, |text| RepoMountId::new(&text))?,
                                working_tree: PathBuf::from(row.get::<_, String>(1)?),
                                folders: text_column(row, 2, |value| serde_json::from_str(&value))?,
                                pending: row.get(3)?,
                            })
                        },
                    )
                    .optional()?)
            })
            .await
    }

    async fn read_stopped_conversions(
        &self,
    ) -> Result<Vec<(SessionId, Option<Place>)>, SessionConversionError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(&SELECT_STOPPED_CONVERSIONS_SQL)?
                    .query_map([], |row| {
                        Ok((
                            text_column(row, 0, |text| SessionId::new(&text))?,
                            place_column(row, 1)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
    }

    async fn read_files_dealt_with(
        &self,
        session_id: SessionId,
    ) -> Result<HashSet<Vec<u8>>, SessionConversionError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(SELECT_FILES_DEALT_WITH_SQL)?
                    .query_map(
                        named_params! { "@session_id": session_id.text().as_str() },
                        |row| row.get::<_, Vec<u8>>(0),
                    )?
                    .collect::<rusqlite::Result<HashSet<_>>>()?)
            })
            .await
    }

    // A count with no GROUP BY answers exactly one row.
    async fn read_file_counts(
        &self,
        session_id: SessionId,
    ) -> Result<SessionConvertResponse, SessionConversionError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(&SELECT_FILE_COUNTS_SQL)?
                    .query_row(
                        named_params! { "@session_id": session_id.text().as_str() },
                        |row| {
                            Ok(SessionConvertResponse {
                                copied_count: safe_int_column::<0>(row, 0)?,
                                skipped_count: safe_int_column::<0>(row, 1)?,
                            })
                        },
                    )?)
            })
            .await
    }

    async fn append_converted(
        &self,
        payload: SessionConvertedPayload,
    ) -> Result<(), SessionConversionError> {
        let session_id = payload.session_id;
        let repo_mount_id = payload.repo_mount_id;
        let note = payload
            .note
            .as_ref()
            .map(|note| crate::messaging::delivery_note(session_id, note.as_str()));
        let draft =
            SessionEventDraft::of_session(session_id, &SessionEvent::SessionConverted(payload))?;
        let mut linkage = SessionEventLinkage {
            transactional_prelude: vec![
                WriteStatement {
                    sql: Cow::Borrowed(OPEN_CHAT_SQL.as_str()),
                    bindings: StatementBindings::Named(vec![text_binding(
                        "@session_id",
                        session_id.text().as_str(),
                    )]),
                    expected_row_count: Some(1),
                },
                WriteStatement {
                    sql: Cow::Borrowed(RECORD_CONVERTED_PROJECT_SQL),
                    bindings: StatementBindings::Named(vec![
                        text_binding("@session_id", session_id.text().as_str()),
                        text_binding("@repo_mount_id", repo_mount_id.text().as_str()),
                    ]),
                    expected_row_count: Some(1),
                },
            ],
            ..SessionEventLinkage::default()
        };
        linkage.transactional_prelude.extend(note);
        match self.appender.append(draft, linkage).await {
            Ok(_receipt) => Ok(()),
            Err(error) if error.refused_statement_index() == Some(OPEN_CHAT_GUARD_INDEX) => {
                Err(SessionConversionError::NoLongerOpenChat { session_id })
            }
            Err(error) => Err(error.into()),
        }
    }
}

fn read_session_facts(
    connection: &Connection,
    session_id: SessionId,
) -> Result<Option<ChatFacts>, SessionConversionError> {
    Ok(connection
        .prepare_cached(SELECT_SESSION_FACTS_SQL)?
        .query_row(
            named_params! { "@session_id": session_id.text().as_str() },
            |row| {
                Ok(ChatFacts {
                    shape: text_column(row, 0, closed_word)?,
                    state: text_column(row, 1, closed_word)?,
                    place: place_column(row, 2)?,
                })
            },
        )
        .optional()?)
}

// The conversion's record under the request's key: a new one, or, for a conversion that stopped
// part way, its own taken over on the mount its repository is attached as now.
fn conversion_record_statement(
    key: &ClientUuid,
    session_id: SessionId,
    repo_mount_id: RepoMountId,
    working_tree: &Path,
    folders: FolderIdentities,
    is_resumed: bool,
) -> WriteStatement {
    let mut bindings = vec![
        text_binding("@key", key.as_str()),
        text_binding("@session_id", session_id.text().as_str()),
        text_binding("@repo_mount_id", repo_mount_id.text().as_str()),
    ];
    if is_resumed {
        return WriteStatement {
            sql: Cow::Borrowed(TAKE_OVER_CONVERSION_SQL),
            bindings: StatementBindings::Named(bindings),
            expected_row_count: Some(1),
        };
    }
    bindings.push(text_binding(
        "@folders",
        &serde_json::to_string(&folders).expect("folder identities contain only numbers"),
    ));
    bindings.push(text_binding(
        "@working_tree",
        &working_tree.to_string_lossy(),
    ));
    WriteStatement {
        sql: Cow::Borrowed(RECORD_CONVERSION_SQL),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: Some(1),
    }
}

// The folder a convert attaches for `path` read in `place`'s own form, or `None` for a folder in
// another place. A chat on Windows reads no distribution's share and attaches a `/mnt/<drive>` path
// as the drive path it names, any other path as typed for the resolver to judge; a chat in a
// distribution reads a Linux path as typed; a chat with no place, every chat on macOS and Linux,
// attaches any path as typed.
fn path_in_place(path: &FilesystemPath, place: Option<&Place>) -> Option<FilesystemPath> {
    match place {
        None => Some(path.clone()),
        Some(Place::Windows(_)) if distribution_of(Path::new(path.as_str())).is_some() => None,
        Some(Place::Windows(_)) => Some(drive_path_of(path.as_str()).map_or_else(
            || path.clone(),
            |drive_path| {
                FilesystemPath::new(drive_path).expect(
                    "a drive path is never longer than the path it is read from and holds no NUL",
                )
            },
        )),
        Some(Place::Wsl(_)) => PathRules::Posix
            .is_absolute(path.as_str())
            .then(|| path.clone()),
    }
}

fn refused_for(reason: SessionConversionRefusedReason) -> SessionConversionRefusedDetails {
    SessionConversionRefusedDetails {
        reason: Some(reason),
        repo_mount_id: None,
        place: None,
    }
}

/// `session.conversion.refused` with `details` as its fields; nothing was attached or copied.
fn conversion_refused(message: &str, details: SessionConversionRefusedDetails) -> DomainError {
    DomainError::new(message, RefusalCode::SessionConversionRefused).with_detail(details)
}

/// `session.conversion.incomplete` naming what a conversion did before it stopped.
fn conversion_incomplete(details: &SessionConversionIncompleteDetails) -> DomainError {
    let bound = if details.is_bound {
        "was bound to it but "
    } else {
        ""
    };
    DomainError::new(
        format!(
            "Converting the chat stopped part way: the repository is attached, {} files were \
             copied into it and {} were not, and the session {bound}is still a chat.",
            details.copied_count.get(),
            details.skipped_count.get(),
        ),
        RefusalCode::SessionConversionIncomplete,
    )
    .with_detail(details)
}

#[cfg(test)]
mod tests;
