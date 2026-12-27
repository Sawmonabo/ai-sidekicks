//! `Export all data`: everything the service keeps for the person written into a new folder they
//! picked, one export at a time. `sessions/<id>.jsonl` holds each session's events in the
//! canonical shape with every body decoded, then its queue items and interventions as stored;
//! `files/<session id>/<manifest id>/<name>` each file the session's artifacts hold, every version
//! of a chat folder it holds among them;
//! `sidekicks/` the portable agent files, `workflows/` the workflow library,
//! `accounts.json` each provider account's provider, name and plan, and no credential;
//! `hosted-account.json` the signed-in account's stored public records when available;
//! `README.txt` a line for each part. Sessions are read a page of bounded text at a time and
//! written as they are read, and a body too long for a page is written a frame at a time, so
//! memory stays bounded whatever the store holds. The export writes one line to the service log,
//! when it begins, naming its folder. A failed export removes its folder, so trying again into the
//! same folder starts clean. While it runs, a marker file in its folder and a record in the data
//! folder naming that folder say it has not ended, and both go when it ends; the next start removes
//! the folder of an export a restart cut short, but only while the marker is still in it, so a
//! folder the person moved or reused keeps every file in it.

use std::collections::VecDeque;
use std::error::Error;
use std::fs::File;
use std::io::{self, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension as _};
use serde::Serialize;
use serde_json::Value;
use sidekicks_artifact::export::SESSION_ORIGINALS_SQL;
use sidekicks_artifact::payload_store::{ContentHash, PayloadStore};
use sidekicks_artifact::validation::MANIFEST_FILE_NAME_SQL;
use sidekicks_contracts::account::methods::AccountExportResponse;
use sidekicks_contracts::daemon::data::{DataExportJobId, DataExportProgress};
use sidekicks_contracts::error::ERROR_MESSAGE_MAX_LEN;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::{AtomicWriteError, is_path_gone};
use sidekicks_std::error_description::describe_error;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::text_cut::cut_to_code_points;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::events::content::codec::{BodyStreamError, out_of_memory_read_failure};
use sidekicks_store::events::content::read::{StoredEventContentRow, hydrate_stored_event};
use sidekicks_store::events::session::read::{
    DamagedFromSequenceReader, SessionEventReads, SessionLogReadError, UnloadedBodyEvent,
    malformed_body,
};
use sidekicks_workflow::definitions::file::export_library;
use tokio::sync::watch;
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;

use files::ExportFolder;
use unfinished::record_running_export;

mod files;
mod unfinished;

pub(crate) use unfinished::{
    CutShortExport, RUNNING_EXPORT_RECORD_FILE_NAME, set_aside_cut_short_export,
    wait_for_export_cleanup,
};

const SESSIONS_FOLDER_NAME: &str = "sessions";

const FILES_FOLDER_NAME: &str = "files";

const ACCOUNTS_FILE_NAME: &str = "accounts.json";

const HOSTED_ACCOUNT_FILE_NAME: &str = "hosted-account.json";

const README_FILE_NAME: &str = "README.txt";

// What each part of the folder is, one line each.
const README_LINES: &[&str] = &[
    "sessions/  Each session's events, one JSON object per line in the order they happened, \
     each with its whole text; then the session's queued messages (\"queueItem\") and \
     interventions (\"intervention\") as the app kept them.",
    "files/  Each session's files: a folder per session, and in it a folder per file holding the \
     file under its own name.",
    "sidekicks/  Each saved Sidekick as an importable Markdown file, without account bindings.",
    "workflows/  The latest version of each workflow as a JSON file, with its canvas and package \
     locks. Import a file to open it in the workflow library.",
    "accounts.json  Each provider account's provider, name and plan. No sign-in, token or other \
     credential is in this folder.",
];

const NEXT_SESSION_SQL: &str =
    "SELECT rowid, id FROM sessions WHERE rowid BETWEEN ?1 AND ?2 ORDER BY rowid LIMIT 1";

const QUEUE_ITEMS_SQL: &str = "SELECT id, state, payload, created_at, updated_at FROM queue_items \
     WHERE session_id = ?1 ORDER BY created_at, id";

const INTERVENTIONS_SQL: &str = "SELECT intervention.id, intervention.target_run_id, \
     intervention.type, intervention.state, intervention.payload, intervention.created_at, \
     intervention.resolved_at FROM interventions AS intervention \
     JOIN runs AS run ON run.run_id = intervention.target_run_id \
     WHERE run.session_id = ?1 ORDER BY intervention.created_at, intervention.id";

// The session's own manifests and every version of each chat folder it holds, whichever holding
// chat wrote it, each once.
static ARTIFACT_FILES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, {MANIFEST_FILE_NAME_SQL}, content_hash, size_bytes, created_at
           FROM ({SESSION_ORIGINALS_SQL})
          ORDER BY created_at, id"
    )
});

// Only these columns are read: the registry's other columns stay out of the folder.
const ACCOUNTS_SQL: &str = "SELECT provider, coalesce(display_label, observed_account_email), \
     observed_account_plan FROM provider_accounts ORDER BY created_at, account_id";

// No read when signed out. A signed-in read answers None if its snapshot
// cannot be confirmed before the deadline.
type HostedRead = BoxFuture<'static, Option<AccountExportResponse>>;

/// What an export reads.
pub(crate) struct DataExportDeps {
    /// Select the signed-in account at admission, before the background job starts.
    pub(crate) hosted_account: Arc<dyn Fn() -> Option<HostedRead> + Send + Sync>,
    /// The daemon's database readers.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// The sequence a damaged session's reads stop before.
    pub(crate) read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// The artifact store, whose payloads `files/` copies.
    pub(crate) payloads: Arc<PayloadStore>,
    /// The service's data folder, which holds the running export's record.
    pub(crate) data_folder: RemovalRoot,
}

/// Why an export could not start.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DataExportStartRefusal {
    /// Erasure owns the data until shutdown or a refusal.
    #[error("an erase is running")]
    Erasing,
    /// Another export runs.
    #[error("another export is running")]
    AlreadyRunning(DataExportJobId),
    /// The folder named already exists.
    #[error("the export's folder already exists")]
    DestinationExists,
    /// The folder cannot be made where it was named: its parent is missing or not writable.
    #[error("the export's folder cannot be made there")]
    DestinationNotWritable(#[source] io::Error),
    /// The system refused to make the folder for another reason.
    #[error("the export's folder could not be made")]
    Folder(#[source] io::Error),
}

/// Why an export did not finish.
#[derive(Debug, thiserror::Error)]
enum ExportError {
    #[error("the store could not be read")]
    Read(#[from] DatabaseReadError),
    #[error("the store could not be read")]
    Query(#[from] rusqlite::Error),
    #[error("a session's events could not be read")]
    Log(#[from] SessionLogReadError),
    #[error("a stored row is not what the app writes")]
    Stored(#[source] Box<dyn Error + Send + Sync>),
    #[error("the saved Sidekicks could not be exported")]
    Agents(#[source] sidekicks_ipc::registry::HandlerError),
    #[error("the workflow library could not be exported")]
    Workflows(#[source] Box<dyn Error + Send + Sync>),
    #[error("the export's folder could not be written")]
    Write(#[from] io::Error),
    #[error("a record could not be written as JSON")]
    Json(#[from] serde_json::Error),
    #[error("a write into the export's folder ended before it finished")]
    Interrupted(#[source] JoinError),
    #[error("a private export file could not be written")]
    Record(#[from] AtomicWriteError),
    #[error("the stored payload is missing")]
    MissingPayload,
    #[error("the export was canceled")]
    Canceled,
}

// The running export's hold on the one export slot: dropped, it frees the slot before the export's
// end is published, so a client that sees the end can start the next at once, and a task that
// panicked frees it too and publishes the failure.
struct RunningExport {
    jobs: Arc<Mutex<ExportJobs>>,
    progress: watch::Sender<Option<DataExportProgress>>,
    ended: Option<DataExportProgress>,
}

// One export this run of the service started: its progress and its stop.
struct ExportJob {
    progress: watch::Sender<Option<DataExportProgress>>,
    stop: CancellationToken,
}

/// One admission lock for both destructive erasure and exports of the same store.
#[derive(Default)]
pub(crate) struct ExportJobs {
    /// The active export, whose selection excludes erasure.
    pub(super) running: Option<DataExportJobId>,
    /// Closed from erase admission through shutdown, unless preflight fails.
    pub(super) erasing: bool,
    jobs: VecDeque<(DataExportJobId, ExportJob)>,
}

/// The current and previous export. Active watch receivers keep their terminal
/// result independently of the service's bounded lookup history.
pub(crate) struct DataExports {
    deps: Arc<DataExportDeps>,
    /// Admission and progress, shared with erase before the first caller arrives.
    pub(crate) jobs: Arc<Mutex<ExportJobs>>,
}

/// A session's line that is no event: a queued message or an intervention, as stored.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum KeptRecord {
    QueueItem {
        id: String,
        state: String,
        payload: Value,
        created_at: String,
        updated_at: String,
    },
    #[serde(rename_all = "camelCase")]
    Intervention {
        id: String,
        target_run_id: String,
        r#type: String,
        state: String,
        payload: Value,
        created_at: String,
        resolved_at: Option<String>,
    },
}

/// One provider account as the export writes it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportedAccount {
    provider: String,
    name: Option<String>,
    plan: Option<String>,
}

impl DataExports {
    /// The exports, reading through `deps`.
    pub(crate) fn new(deps: DataExportDeps) -> Self {
        Self {
            deps: Arc::new(deps),
            jobs: Arc::new(Mutex::new(ExportJobs::default())),
        }
    }

    /// Makes the folder at `destination`, private from the moment it exists, and starts an export
    /// into it. Refused while exporting or erasing, when the folder exists, when its parent is
    /// missing or not writable, and when the system refuses the make otherwise, leaving no folder.
    pub(crate) async fn start(
        &self,
        destination: PathBuf,
    ) -> Result<DataExportJobId, DataExportStartRefusal> {
        let job_id = DataExportJobId::try_from(mint_uuid_v7()).expect("a minted UUID is a job id");
        let (progress, _) = watch::channel(None);
        let stop = CancellationToken::new();
        {
            let mut jobs = lock(&self.jobs);
            if jobs.erasing {
                return Err(DataExportStartRefusal::Erasing);
            }
            if let Some(running) = jobs.running {
                return Err(DataExportStartRefusal::AlreadyRunning(running));
            }
            // A competing start or erase can already return this id. Make it
            // followable and cancelable before touching the selected volume.
            jobs.running = Some(job_id);
            if jobs.jobs.len() == 2 {
                jobs.jobs.pop_front();
            }
            jobs.jobs.push_back((
                job_id,
                ExportJob {
                    progress: progress.clone(),
                    stop: stop.clone(),
                },
            ));
        }
        let running = RunningExport {
            jobs: Arc::clone(&self.jobs),
            progress: progress.clone(),
            ended: None,
        };
        let deps = Arc::clone(&self.deps);
        let hosted = (deps.hosted_account)();
        // Transfer the reservation with the blocking operation. Even if the
        // caller disconnects, creation must end in a refusal or an owned job.
        tokio::task::spawn_blocking(move || {
            let folder = match ExportFolder::create(&destination) {
                Ok(folder) => folder,
                Err(error) => {
                    let refusal = match error.kind() {
                        io::ErrorKind::AlreadyExists => DataExportStartRefusal::DestinationExists,
                        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
                            DataExportStartRefusal::DestinationNotWritable(error)
                        }
                        _ if is_path_gone(&error) => {
                            DataExportStartRefusal::DestinationNotWritable(error)
                        }
                        _ => DataExportStartRefusal::Folder(error),
                    };
                    running.end(failed_progress(&refusal));
                    return Err(refusal);
                }
            };
            tracing::info!(folder = %destination.display(), "an export began");
            tokio::spawn(async move {
                let ended = run_export(&deps, &folder, job_id, &progress, &stop, hosted).await;
                running.end(ended);
            });
            Ok(job_id)
        })
        .await
        .map_err(|error| DataExportStartRefusal::Folder(io::Error::other(error)))?
    }

    /// The progress of `job_id` as it changes, which holds `None` until the export has counted its
    /// sessions; `None` for a job outside the retained history.
    pub(crate) fn follow(
        &self,
        job_id: DataExportJobId,
    ) -> Option<watch::Receiver<Option<DataExportProgress>>> {
        let jobs = lock(&self.jobs);
        jobs.jobs
            .iter()
            .find(|(id, _)| *id == job_id)
            .map(|(_, job)| job.progress.subscribe())
    }

    /// Stop `job_id` at the next safe boundary. A finished job keeps its result.
    /// Answers `false` for a job outside the retained history.
    pub(crate) fn cancel(&self, job_id: DataExportJobId) -> bool {
        let jobs = lock(&self.jobs);
        jobs.jobs
            .iter()
            .find(|(id, _)| *id == job_id)
            .map(|(_, job)| job.stop.cancel())
            .is_some()
    }
}

/// Whether `progress` is where an export ends.
pub(crate) fn is_finished(progress: &DataExportProgress) -> bool {
    !matches!(progress, DataExportProgress::Running { .. })
}

impl RunningExport {
    // Frees the slot and publishes `ended`.
    fn end(mut self, ended: DataExportProgress) {
        self.ended = Some(ended);
    }
}

impl Drop for RunningExport {
    fn drop(&mut self) {
        lock(&self.jobs).running = None;
        let ended = self
            .ended
            .take()
            .unwrap_or_else(|| DataExportProgress::Failed {
                message: FreeFormText::new("The export stopped unexpectedly.".to_owned())
                    .expect("the message is text without NUL"),
            });
        self.progress.send_replace(Some(ended));
    }
}

// A failed export is discarded only through the marker and handles that
// recorded it. Cancellation retains every file already published.
async fn run_export(
    deps: &DataExportDeps,
    folder: &ExportFolder,
    job_id: DataExportJobId,
    progress: &watch::Sender<Option<DataExportProgress>>,
    stop: &CancellationToken,
    hosted: Option<HostedRead>,
) -> DataExportProgress {
    let result = async {
        let pending = match record_running_export(&deps.data_folder, folder, job_id).await {
            Ok(pending) => pending,
            Err(error) => {
                // A collision or an uncertain marker never grants recursive removal.
                let folder = folder.clone();
                tokio::task::spawn_blocking(move || {
                    if let Err(failure) = folder.held.remove_empty(&folder.path) {
                        tracing::warn!(
                            error = &failure as &(dyn Error + 'static),
                            "Could not remove an empty export folder"
                        );
                    }
                })
                .await
                .map_err(ExportError::Interrupted)?;
                return Err(error);
            }
        };
        let written = write_export(deps, folder, progress, stop, hosted).await;
        match written {
            Ok(_) | Err(ExportError::Canceled) => {
                pending.finish().await?;
                written
            }
            Err(error) => {
                pending.remove().await;
                Err(error)
            }
        }
    }
    .await;
    match result {
        Ok(sessions_exported) => DataExportProgress::Completed {
            path: folder_path(&folder.path),
            sessions_exported,
            total_bytes: folder.bytes(),
        },
        Err(ExportError::Canceled) => DataExportProgress::Canceled {
            path: folder_path(&folder.path),
        },
        Err(failure) => failed_progress(&failure),
    }
}

fn failed_progress(failure: &(dyn Error + 'static)) -> DataExportProgress {
    let message = describe_error(failure);
    DataExportProgress::Failed {
        message: FreeFormText::new(cut_to_code_points(&message, ERROR_MESSAGE_MAX_LEN).to_owned())
            .expect("a failure's description is text without NUL"),
    }
}

fn check_stop(stop: &CancellationToken) -> Result<(), ExportError> {
    if stop.is_cancelled() {
        Err(ExportError::Canceled)
    } else {
        Ok(())
    }
}

async fn write_export(
    deps: &DataExportDeps,
    destination: &ExportFolder,
    progress: &watch::Sender<Option<DataExportProgress>>,
    stop: &CancellationToken,
    hosted: Option<HostedRead>,
) -> Result<SafeInt<0>, ExportError> {
    check_stop(stop)?;
    let root = destination.clone();
    let payloads = Arc::clone(&deps.payloads);
    let damaged = Arc::clone(&deps.read_damaged_from_sequence);
    let canceled = stop.clone();
    let progress = progress.clone();
    let exported = deps
        .reads
        .read(ReadLength::Long, move |reader| {
            let sessions = root.child(SESSIONS_FOLDER_NAME)?;
            let files = root.child(FILES_FOLDER_NAME)?;
            write_sessions(
                reader, &sessions, &files, &payloads, &*damaged, &canceled, &progress,
            )
        })
        .await?;
    check_stop(stop)?;

    let root = destination.clone();
    let agents = tokio::task::spawn_blocking(move || root.child("sidekicks"))
        .await
        .map_err(ExportError::Interrupted)??;
    sidekicks_agent::definition::registry::export_library(&deps.reads, stop, move |name, bytes| {
        agents.document(name, bytes)
    })
    .await
    .map_err(ExportError::Agents)?;
    check_stop(stop)?;

    let root = destination.clone();
    let canceled = stop.clone();
    deps.reads
        .read(ReadLength::Long, move |connection| {
            let workflows = root.child("workflows")?;
            export_library(connection, &canceled, |name, bytes| {
                workflows.document(name, bytes)
            })
            .map_err(ExportError::Workflows)?;
            check_stop(&canceled)?;
            root.write(Path::new(ACCOUNTS_FILE_NAME), |file| {
                write_accounts(connection, file, &canceled)
            })
        })
        .await?;
    check_stop(stop)?;

    let hosted = match hosted {
        Some(read) => Some(
            stop.run_until_cancelled(read)
                .await
                .ok_or(ExportError::Canceled)?,
        ),
        None => None,
    };
    check_stop(stop)?;
    let root = destination.clone();
    tokio::task::spawn_blocking(move || {
        let mut readme = README_LINES.join("\n\n");
        if let Some(snapshot) = hosted {
            readme.push_str("\n\n");
            match snapshot {
                Some(snapshot) => {
                    root.write(Path::new(HOSTED_ACCOUNT_FILE_NAME), |file| {
                        serde_json::to_writer_pretty(&mut *file, &snapshot)?;
                        writeln!(file)?;
                        Ok(())
                    })?;
                    readme.push_str(HOSTED_ACCOUNT_FILE_NAME);
                    readme
                        .push_str("  Your hosted account, computers, linked devices and passkeys.");
                }
                None => readme.push_str(
                    "Your hosted account data is missing from this export. Check your connection \
                     and sign-in, then export again.",
                ),
            }
        }
        root.write(Path::new(README_FILE_NAME), |file| {
            Ok(writeln!(file, "{readme}")?)
        })
    })
    .await
    .map_err(ExportError::Interrupted)??;
    check_stop(stop)?;
    Ok(exported)
}

// Page forward only as far as the last row present at admission. Close each
// session's snapshot before reading the next one so the WAL can be reclaimed.
fn write_sessions(
    connection: &Connection,
    sessions: &ExportFolder,
    files: &ExportFolder,
    payloads: &PayloadStore,
    damaged: &DamagedFromSequenceReader,
    stop: &CancellationToken,
    progress: &watch::Sender<Option<DataExportProgress>>,
) -> Result<SafeInt<0>, ExportError> {
    let (total, last): (usize, Option<i64>) =
        connection.query_row("SELECT COUNT(*), MAX(rowid) FROM sessions", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    let mut exported = 0;
    let mut next = i64::MIN;
    let mut query = connection.prepare_cached(NEXT_SESSION_SQL)?;
    while exported < total {
        check_stop(stop)?;
        let Some((row, text)) = query
            .query_row((next, last), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .optional()?
        else {
            break;
        };
        let id = SessionId::new(&text).map_err(|error| ExportError::Stored(error.into()))?;
        progress.send_replace(Some(DataExportProgress::Running {
            sessions_exported: SafeInt::from_usize(exported),
            sessions_total: SafeInt::from_usize(total),
        }));
        sessions.write(Path::new(&format!("{text}.jsonl")), |file| {
            write_session(connection, &id, file, damaged, stop)
        })?;
        write_session_files(connection, &id, files, payloads, stop)?;
        exported += 1;
        let Some(after) = row.checked_add(1) else {
            break;
        };
        next = after;
    }
    Ok(SafeInt::from_usize(exported))
}

// Writes `sessions/<id>.jsonl`: the session's events a page at a time, a body too long for a page
// a frame at a time, then its queue items and interventions. A cancel stops it between pages.
fn write_session(
    connection: &Connection,
    session_id: &SessionId,
    file: &mut BufWriter<&File>,
    read_damaged_from_sequence: &DamagedFromSequenceReader,
    stop: &CancellationToken,
) -> Result<(), ExportError> {
    let reads = SessionEventReads::new(connection, read_damaged_from_sequence);
    // One snapshot for the session, so a body a page names is still there when it is read.
    let snapshot = reads.snapshot()?;
    let mut after_position = -1;
    loop {
        check_stop(stop)?;
        let page = reads.read_page_hydrated(session_id, after_position, None)?;
        let Some(last) = page.last_sequence() else {
            break;
        };
        after_position = last;
        for event in &page.events {
            write_line(file, event)?;
        }
        if let Some(unloaded) = page.oversized {
            write_streamed_line(file, connection, unloaded)?;
        }
    }
    write_queued_records(connection, session_id, file, stop)?;
    snapshot.commit()?;
    Ok(())
}

fn write_line(file: &mut BufWriter<&File>, record: &impl Serialize) -> Result<(), ExportError> {
    serde_json::to_writer(&mut *file, record)?;
    file.write_all(b"\n")?;
    Ok(())
}

// The member that holds a hydrated event's body, as JSON writes it with an empty body.
const EMPTY_BODY_MEMBER: &[u8] = b"\"body\":\"\"";

// Writes `unloaded`'s line as `write_line` would write it with its body whole, reading the body
// a frame at a time: the line is written with an empty body up to the body's opening quote, then
// each frame's text escaped as JSON escapes it, then the rest of the line. A frame ends between
// characters, so escaping it alone escapes it as the whole body would be.
fn write_streamed_line(
    file: &mut BufWriter<&File>,
    connection: &Connection,
    unloaded: UnloadedBodyEvent,
) -> Result<(), ExportError> {
    let shell = serde_json::to_vec(&hydrate_stored_event(StoredEventContentRow {
        envelope: unloaded.event.clone(),
        content_payload: Some(String::new()),
        content_length: unloaded.content_length(),
    }))?;
    // The body is the line's last text member, so its empty form is the last match.
    let body_start = shell
        .windows(EMPTY_BODY_MEMBER.len())
        .rposition(|member| member == EMPTY_BODY_MEMBER)
        .expect("a line with an available body holds its body member")
        + EMPTY_BODY_MEMBER.len()
        - 1;
    file.write_all(&shell[..body_start])?;
    let mut escaped = Vec::new();
    unloaded
        .stream(connection, |frame| {
            escaped.clear();
            serde_json::to_writer(&mut escaped, frame).map_err(io::Error::from)?;
            // The frame's text, without the quotes JSON writes around a string.
            file.write_all(&escaped[1..escaped.len() - 1])
        })
        .map_err(|error| match error {
            BodyStreamError::Read(error) => ExportError::Query(error),
            BodyStreamError::OutOfMemory => ExportError::Query(out_of_memory_read_failure()),
            BodyStreamError::Write(error) => ExportError::Write(error),
            damaged @ BodyStreamError::Damaged(_) => {
                ExportError::Log(malformed_body(&unloaded.event, damaged).into())
            }
        })?;
    file.write_all(&shell[body_start..])?;
    file.write_all(b"\n")?;
    Ok(())
}

fn stored_json(text: &str) -> Result<Value, ExportError> {
    serde_json::from_str(text).map_err(|failure| ExportError::Stored(failure.into()))
}

fn write_queued_records(
    connection: &Connection,
    session_id: &SessionId,
    file: &mut BufWriter<&File>,
    stop: &CancellationToken,
) -> Result<(), ExportError> {
    let id = session_id.text();
    let session = [id.as_str()];
    let mut items = connection.prepare_cached(QUEUE_ITEMS_SQL)?;
    let mut rows = items.query(session)?;
    while let Some(row) = rows.next()? {
        check_stop(stop)?;
        write_line(
            file,
            &KeptRecord::QueueItem {
                id: row.get(0)?,
                state: row.get(1)?,
                payload: stored_json(&row.get::<_, String>(2)?)?,
                created_at: row.get(3)?,
                updated_at: row.get(4)?,
            },
        )?;
    }
    let mut interventions = connection.prepare_cached(INTERVENTIONS_SQL)?;
    let mut rows = interventions.query(session)?;
    while let Some(row) = rows.next()? {
        check_stop(stop)?;
        write_line(
            file,
            &KeptRecord::Intervention {
                id: row.get(0)?,
                target_run_id: row.get(1)?,
                r#type: row.get(2)?,
                state: row.get(3)?,
                payload: stored_json(&row.get::<_, String>(4)?)?,
                created_at: row.get(5)?,
                resolved_at: row.get(6)?,
            },
        )?;
    }
    Ok(())
}

// Copies each file the session's artifacts hold into `files/<session id>/<manifest id>/`, under
// its own name with any folder part dropped; a payload the store no longer holds is told in the
// service log and skipped.
fn write_session_files(
    connection: &Connection,
    session_id: &SessionId,
    files_folder: &ExportFolder,
    payloads: &PayloadStore,
    stop: &CancellationToken,
) -> Result<(), ExportError> {
    let mut statement = connection.prepare_cached(&ARTIFACT_FILES_SQL)?;
    let mut rows = statement.query([session_id.text().as_str()])?;
    let mut folder = None;
    while let Some(row) = rows.next()? {
        check_stop(stop)?;
        if folder.is_none() {
            folder = Some(files_folder.child(session_id.text().as_str())?);
        }
        let session = folder.as_ref().expect("the session has a files folder");
        let manifest_id: String = row.get(0)?;
        let file_name: Option<String> = row.get(1)?;
        let hash = ContentHash::from_stored(row.get(2)?)
            .map_err(|failure| ExportError::Stored(failure.into()))?;
        let size = row.get(3)?;
        let name = file_name
            .as_deref()
            .and_then(|name| Path::new(name).file_name())
            .unwrap_or_else(|| manifest_id.as_ref());
        let folder = session.child(&manifest_id)?;
        let result = folder.write(Path::new(name), |file| {
            match payloads.copy_verified(&hash, size, file, || stop.is_cancelled()) {
                Ok(true) => Ok(()),
                Ok(false) => Err(ExportError::MissingPayload),
                Err(error) if error.kind() == io::ErrorKind::Interrupted && stop.is_cancelled() => {
                    Err(ExportError::Canceled)
                }
                Err(error) => Err(error.into()),
            }
        });
        match result {
            Err(ExportError::MissingPayload) => tracing::warn!(
                manifest = %manifest_id,
                "an export left out a file the store no longer holds"
            ),
            other => other?,
        }
    }
    Ok(())
}

fn write_accounts(
    connection: &Connection,
    file: &mut BufWriter<&File>,
    stop: &CancellationToken,
) -> Result<(), ExportError> {
    let mut statement = connection.prepare_cached(ACCOUNTS_SQL)?;
    let mut rows = statement.query([])?;
    write!(file, "[")?;
    let mut separator = "\n  ";
    while let Some(row) = rows.next()? {
        check_stop(stop)?;
        write!(file, "{separator}")?;
        serde_json::to_writer(
            &mut *file,
            &ExportedAccount {
                provider: row.get(0)?,
                name: row.get(1)?,
                plan: row.get(2)?,
            },
        )?;
        separator = ",\n  ";
    }
    writeln!(file, "\n]")?;
    Ok(())
}

fn folder_path(folder: &Path) -> FilesystemPath {
    FilesystemPath::new(folder.to_string_lossy().into_owned())
        .expect("a folder the export made is a path")
}

#[cfg(test)]
mod tests;
