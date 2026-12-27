//! `Export all data`: everything the service keeps for the person written into a new folder they
//! picked, one export at a time. `sessions/<id>.jsonl` holds each session's events in the
//! canonical shape with every body decoded, then its queue items and interventions as stored;
//! `files/<session id>/<manifest id>/<name>` each file the session's artifacts hold, every version
//! of a chat folder it holds among them;
//! `agents/` the portable agent files, `workflows/` the workflow library,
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

use std::collections::HashMap;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use futures::future::BoxFuture;
use rusqlite::Connection;
use serde::Serialize;
use serde_json::Value;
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
use sidekicks_std::error_description::describe_error;
use sidekicks_std::file::atomic_write::AtomicWriteError;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::text_cut::cut_to_code_points;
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
use walkdir::WalkDir;

use unfinished::{
    UNFINISHED_MARKER_FILE_NAME, forget_running_export, record_running_export, remove_failed_export,
};

mod unfinished;

pub(crate) use unfinished::{
    CutShortExport, RUNNING_EXPORT_RECORD_FILE_NAME, set_aside_cut_short_export,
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
    "agents/  Each saved sidekick as an importable Markdown file, without account bindings.",
    "workflows/  The latest version of each workflow as a JSON file, with its canvas and package \
     locks. Import a file to open it in the workflow library.",
    "accounts.json  Each provider account's provider, name and plan. No sign-in, token or other \
     credential is in this folder.",
];

const SESSION_IDS_SQL: &str = "SELECT id FROM sessions ORDER BY rowid";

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
        "SELECT id, {MANIFEST_FILE_NAME_SQL}, content_hash, created_at FROM artifact_manifests \
         WHERE session_id = ?1 AND first_page_of IS NULL \
         UNION \
         SELECT manifests.id, {MANIFEST_FILE_NAME_SQL}, manifests.content_hash, \
                manifests.created_at \
           FROM managed_folder_holds AS hold \
           JOIN artifact_manifests AS manifests \
             ON manifests.repo_mount_id = hold.repo_mount_id \
            AND manifests.workspace_path IS NOT NULL \
          WHERE hold.session_id = ?1 \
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
    pub(crate) data_folder: PathBuf,
}

/// Why an export could not start.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DataExportStartRefusal {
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
    #[error("the saved agents could not be exported")]
    Agents(#[source] sidekicks_ipc::registry::HandlerError),
    #[error("the workflow library could not be exported")]
    Workflows(#[source] Box<dyn Error + Send + Sync>),
    #[error("the export's folder could not be written")]
    Write(#[from] io::Error),
    #[error("a record could not be written as JSON")]
    Json(#[from] serde_json::Error),
    #[error("the export's folder could not be measured")]
    Measure(#[source] io::Error),
    #[error("a write into the export's folder ended before it finished")]
    Interrupted(#[source] JoinError),
    #[error("the running export could not be recorded")]
    Record(#[from] AtomicWriteError),
    #[error("the export's marker could not be removed from its folder")]
    Marker(#[source] io::Error),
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

#[derive(Default)]
struct ExportJobs {
    running: Option<DataExportJobId>,
    jobs: HashMap<DataExportJobId, ExportJob>,
}

/// The service's exports: the one running, and each this run started, for its last state.
pub(crate) struct DataExports {
    deps: Arc<DataExportDeps>,
    jobs: Arc<Mutex<ExportJobs>>,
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
    /// into it. Refused while another runs, when the folder already exists, when its parent is
    /// missing or not writable, and when the system refuses the make otherwise, leaving no folder.
    pub(crate) fn start(
        &self,
        destination: PathBuf,
    ) -> Result<DataExportJobId, DataExportStartRefusal> {
        let mut jobs = lock(&self.jobs);
        if let Some(running) = jobs.running {
            return Err(DataExportStartRefusal::AlreadyRunning(running));
        }
        match sidekicks_platforms::create_new_private_folder(&destination) {
            Ok(()) => {}
            Err(failure) if failure.kind() == io::ErrorKind::AlreadyExists => {
                return Err(DataExportStartRefusal::DestinationExists);
            }
            Err(failure)
                if matches!(
                    failure.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::NotADirectory
                        | io::ErrorKind::PermissionDenied
                        | io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                return Err(DataExportStartRefusal::DestinationNotWritable(failure));
            }
            Err(failure) => return Err(DataExportStartRefusal::Folder(failure)),
        }
        let job_id = DataExportJobId::try_from(mint_uuid_v7()).expect("a minted UUID is a job id");
        // Nothing is said until the export knows how many sessions it holds.
        let (progress, _) = watch::channel(None);
        let stop = CancellationToken::new();
        jobs.running = Some(job_id);
        jobs.jobs.insert(
            job_id,
            ExportJob {
                progress: progress.clone(),
                stop: stop.clone(),
            },
        );
        tracing::info!(folder = %destination.display(), "an export began");
        let deps = Arc::clone(&self.deps);
        let running = RunningExport {
            jobs: Arc::clone(&self.jobs),
            progress: progress.clone(),
            ended: None,
        };
        let hosted = (deps.hosted_account)();
        tokio::spawn(async move {
            let ended = run_export(&deps, &destination, job_id, &progress, &stop, hosted).await;
            running.end(ended);
        });
        Ok(job_id)
    }

    /// The progress of `job_id` as it changes, which holds `None` until the export has counted its
    /// sessions; `None` for a job this run did not start.
    pub(crate) fn follow(
        &self,
        job_id: DataExportJobId,
    ) -> Option<watch::Receiver<Option<DataExportProgress>>> {
        let jobs = lock(&self.jobs);
        jobs.jobs.get(&job_id).map(|job| job.progress.subscribe())
    }

    /// Stops `job_id` once its current session is written; a finished job stays as it ended.
    /// Answers `false` for a job this run did not start.
    pub(crate) fn cancel(&self, job_id: DataExportJobId) -> bool {
        let jobs = lock(&self.jobs);
        jobs.jobs
            .get(&job_id)
            .map(|job| job.stop.cancel())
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

// The export of `job_id` into `destination`, recorded as running until it ends, answering how it
// ended. A failed export whose folder could not be removed keeps its record, so the next start
// removes the folder.
async fn run_export(
    deps: &DataExportDeps,
    destination: &Path,
    job_id: DataExportJobId,
    progress: &watch::Sender<Option<DataExportProgress>>,
    stop: &CancellationToken,
    hosted: Option<HostedRead>,
) -> DataExportProgress {
    let ended = match write_recorded_export(deps, destination, job_id, progress, stop, hosted).await
    {
        Ok(None) => DataExportProgress::Canceled {
            path: folder_path(destination),
        },
        Ok(Some((sessions_exported, total_bytes))) => DataExportProgress::Completed {
            path: folder_path(destination),
            sessions_exported,
            total_bytes: SafeInt::new(total_bytes).expect("an export's bytes are a safe integer"),
        },
        Err(failure) => {
            let message = describe_error(&failure);
            let failed = DataExportProgress::Failed {
                message: FreeFormText::new(
                    cut_to_code_points(&message, ERROR_MESSAGE_MAX_LEN).to_owned(),
                )
                .expect("a failure's description is text without NUL"),
            };
            if let Err(removal_failure) = remove_failed_export(destination, job_id).await {
                tracing::warn!(
                    folder = %destination.display(),
                    error = &removal_failure as &(dyn Error + 'static),
                    "the failed export's folder could not be removed; the next start tries again"
                );
                return failed;
            }
            failed
        }
    };
    forget_running_export(&deps.data_folder).await;
    ended
}

// Records the export as running, writes it and takes its marker out, answering the sessions it
// holds and its bytes, or `None` when it was canceled.
async fn write_recorded_export(
    deps: &DataExportDeps,
    destination: &Path,
    job_id: DataExportJobId,
    progress: &watch::Sender<Option<DataExportProgress>>,
    stop: &CancellationToken,
    hosted: Option<HostedRead>,
) -> Result<Option<(SafeInt<0>, u64)>, ExportError> {
    record_running_export(&deps.data_folder, destination, job_id).await?;
    let sessions_exported = write_export(deps, destination, progress, stop, hosted).await?;
    // Gone before the folder is measured, so a finished export neither counts nor holds it.
    tokio::fs::remove_file(destination.join(UNFINISHED_MARKER_FILE_NAME))
        .await
        .map_err(ExportError::Marker)?;
    if stop.is_cancelled() {
        return Ok(None);
    }
    let total_bytes = folder_bytes(destination.to_path_buf()).await?;
    Ok(Some((sessions_exported, total_bytes)))
}

// The store owns the artifacts for every session, including those in a distribution.
// A canceled export retains the files already written.
async fn write_export(
    deps: &DataExportDeps,
    destination: &Path,
    progress: &watch::Sender<Option<DataExportProgress>>,
    stop: &CancellationToken,
    hosted: Option<HostedRead>,
) -> Result<SafeInt<0>, ExportError> {
    let session_ids = deps.reads.read(ReadLength::Long, read_session_ids).await?;
    let total = SafeInt::from_usize(session_ids.len());
    let sessions_folder = destination.join(SESSIONS_FOLDER_NAME);
    let files_folder = destination.join(FILES_FOLDER_NAME);
    let made_folders = [sessions_folder.clone(), files_folder.clone()];
    tokio::task::spawn_blocking(move || made_folders.iter().try_for_each(fs::create_dir_all))
        .await
        .map_err(ExportError::Interrupted)??;
    for (exported, session_id) in session_ids.into_iter().enumerate() {
        if stop.is_cancelled() {
            return Ok(SafeInt::from_usize(exported));
        }
        progress.send_replace(Some(DataExportProgress::Running {
            sessions_exported: SafeInt::from_usize(exported),
            sessions_total: total,
        }));
        let sessions_folder = sessions_folder.clone();
        let files_folder = files_folder.clone();
        let payloads = Arc::clone(&deps.payloads);
        let read_damaged_from_sequence = Arc::clone(&deps.read_damaged_from_sequence);
        let stop = stop.clone();
        deps.reads
            .read(ReadLength::Long, move |connection| {
                write_session(
                    connection,
                    &session_id,
                    &sessions_folder,
                    &*read_damaged_from_sequence,
                    &stop,
                )?;
                write_session_files(connection, &session_id, &files_folder, &payloads)
            })
            .await?;
    }
    sidekicks_agent::definition::registry::export_library(
        &deps.reads,
        &destination.join("agents"),
        stop,
    )
    .await
    .map_err(ExportError::Agents)?;
    if stop.is_cancelled() {
        return Ok(total);
    }
    let workflows = destination.join("workflows");
    let canceled = stop.clone();
    deps.reads
        .read(ReadLength::Long, move |connection| {
            export_library(connection, &workflows, &canceled).map_err(ExportError::Workflows)
        })
        .await?;
    if stop.is_cancelled() {
        return Ok(total);
    }
    let accounts = deps.reads.read(ReadLength::Short, read_accounts).await?;
    let hosted = match hosted {
        Some(read) => stop.run_until_cancelled(read).await,
        None => None,
    };
    if stop.is_cancelled() {
        return Ok(total);
    }
    let folder = destination.to_path_buf();
    tokio::task::spawn_blocking(move || {
        write_json(&folder.join(ACCOUNTS_FILE_NAME), &accounts)?;
        let mut readme = README_LINES.join("\n\n");
        if let Some(snapshot) = hosted {
            readme.push_str("\n\n");
            match snapshot {
                Some(snapshot) => {
                    write_json(&folder.join(HOSTED_ACCOUNT_FILE_NAME), &snapshot)?;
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
        writeln!(File::create_new(folder.join(README_FILE_NAME))?, "{readme}")?;
        Ok::<_, ExportError>(())
    })
    .await
    .map_err(ExportError::Interrupted)??;
    Ok(total)
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), ExportError> {
    let mut file = BufWriter::new(File::create_new(path)?);
    serde_json::to_writer_pretty(&mut file, value)?;
    writeln!(file)?;
    file.flush()?;
    Ok(())
}

fn read_session_ids(connection: &Connection) -> Result<Vec<SessionId>, ExportError> {
    let texts = connection
        .prepare_cached(SESSION_IDS_SQL)?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    texts
        .iter()
        .map(|text| SessionId::new(text).map_err(|failure| ExportError::Stored(failure.into())))
        .collect()
}

// Writes `sessions/<id>.jsonl`: the session's events a page at a time, a body too long for a page
// a frame at a time, then its queue items and interventions. A cancel stops it between pages.
fn write_session(
    connection: &Connection,
    session_id: &SessionId,
    sessions_folder: &Path,
    read_damaged_from_sequence: &DamagedFromSequenceReader,
    stop: &CancellationToken,
) -> Result<(), ExportError> {
    let path = sessions_folder.join(format!("{}.jsonl", session_id.text().as_str()));
    let mut file = BufWriter::new(File::create(path)?);
    let reads = SessionEventReads::new(connection, read_damaged_from_sequence);
    // One snapshot for the session, so a body a page names is still there when it is read.
    let snapshot = reads.snapshot()?;
    let mut after_position = -1;
    loop {
        if stop.is_cancelled() {
            break;
        }
        let page = reads.read_page_hydrated(session_id, after_position, None)?;
        let Some(last) = page.last_sequence() else {
            break;
        };
        after_position = last;
        for event in &page.events {
            write_line(&mut file, event)?;
        }
        if let Some(unloaded) = page.oversized {
            write_streamed_line(&mut file, connection, unloaded)?;
        }
    }
    write_queued_records(connection, session_id, &mut file)?;
    snapshot.commit()?;
    file.into_inner()
        .map_err(io::IntoInnerError::into_error)?
        .sync_all()?;
    Ok(())
}

fn write_line(file: &mut BufWriter<File>, record: &impl Serialize) -> Result<(), ExportError> {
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
    file: &mut BufWriter<File>,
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
    file: &mut BufWriter<File>,
) -> Result<(), ExportError> {
    let id = session_id.text();
    let session = [id.as_str()];
    let mut items = connection.prepare_cached(QUEUE_ITEMS_SQL)?;
    let mut rows = items.query(session)?;
    while let Some(row) = rows.next()? {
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
    files_folder: &Path,
    payloads: &PayloadStore,
) -> Result<(), ExportError> {
    let mut statement = connection.prepare_cached(&ARTIFACT_FILES_SQL)?;
    let rows = statement.query_map([session_id.text().as_str()], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (manifest_id, file_name, content_hash) = row?;
        let content_hash = ContentHash::from_stored(content_hash)
            .map_err(|failure| ExportError::Stored(failure.into()))?;
        let name = file_name
            .as_deref()
            .and_then(|name| Path::new(name).file_name())
            .map_or_else(|| manifest_id.clone().into(), ToOwned::to_owned);
        let folder = files_folder
            .join(session_id.text().as_str())
            .join(&manifest_id);
        fs::create_dir_all(&folder)?;
        match fs::copy(payloads.object_path_of(&content_hash), folder.join(name)) {
            Ok(_bytes) => {}
            Err(failure) if failure.kind() == io::ErrorKind::NotFound => tracing::warn!(
                manifest = %manifest_id,
                "an export left out a file the store no longer holds"
            ),
            Err(failure) => return Err(failure.into()),
        }
    }
    Ok(())
}

fn read_accounts(connection: &Connection) -> Result<Vec<ExportedAccount>, ExportError> {
    Ok(connection
        .prepare_cached(ACCOUNTS_SQL)?
        .query_map([], |row| {
            Ok(ExportedAccount {
                provider: row.get(0)?,
                name: row.get(1)?,
                plan: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn folder_path(folder: &Path) -> FilesystemPath {
    FilesystemPath::new(folder.to_string_lossy().into_owned())
        .expect("a folder the export made is a path")
}

// The bytes of every file under `folder`. Fails when an entry cannot be read, or when the walk's
// task does not finish.
async fn folder_bytes(folder: PathBuf) -> Result<u64, ExportError> {
    tokio::task::spawn_blocking(move || {
        let mut total_bytes = 0;
        for entry in WalkDir::new(folder) {
            let metadata = entry.and_then(|entry| entry.metadata())?;
            if metadata.is_file() {
                total_bytes += metadata.len();
            }
        }
        Ok::<_, walkdir::Error>(total_bytes)
    })
    .await
    .map_err(|failure| ExportError::Measure(io::Error::other(failure)))?
    .map_err(|failure| ExportError::Measure(failure.into()))
}

#[cfg(test)]
mod tests;
