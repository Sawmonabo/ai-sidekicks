//! Chat folders, their write watches and the operations that run where the folder lives.

use std::collections::HashMap;
use std::error::Error;
use std::fs::File;
use std::io::{self, Read, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{
    FileFacts, RegularFileOpen, Spawner, file_facts_of, open_regular_file,
    wsl::{self, WslStream},
};
use sidekicks_store::events::session::pending::PendingSessions;
use tokio::io::AsyncReadExt as _;
use tokio::sync::mpsc;
use tokio_util::io::SyncIoBridge;
use tokio_util::task::AbortOnDropHandle;

use self::service::{
    DocumentCounts, MANAGED_WORKSPACES_FOLDER_NAME, count_documents, make_repository, prepare,
};
use self::watermark::{path_for, read_managed_writes_watermark};
use self::write_watcher::{
    ManagedWorkspaceReport, ManagedWorkspaceWrite, ManagedWorkspaceWriteWatcher,
};
use crate::git::is_checkout_path;
use crate::git::process::GitRunner;
use crate::wsl::{Request, Work};

pub mod service;
pub mod watermark;
pub mod write_watcher;

/// A managed folder key is the founding chat id or the receiving mount id.
#[derive(Serialize, Deserialize)]
pub(crate) enum Task {
    /// Prepare the parent directory and resolve the chat folder path.
    Prepare(SessionId),
    /// Initialize the chat folder as a Git repository.
    Create(SessionId),
    /// Remove the chat folder and its contents.
    Delete(SessionId),
    /// Stream a regular file from the chat folder if available.
    Read(SessionId, PathBuf),
    /// Check whether the relative path denotes a folder in the chat.
    IsFolder(SessionId, PathBuf),
    /// Report writes and document counts since the last completed scan.
    Watch(SystemTime),
}

impl Task {
    fn request(self) -> Request {
        Request(Work::Managed(self))
    }
}

#[derive(Serialize, Deserialize)]
enum Notice {
    Write(ManagedWorkspaceWrite),
    CaughtUp(SystemTime),
    Count(SessionId, u64),
}

/// Runs one operation inside a distribution, without access to the daemon's mount rows.
pub(crate) async fn serve(git: &GitRunner, task: Task, mut stream: WslStream) -> io::Result<()> {
    let root = wsl::guest_folders(git.spawner())?
        .data
        .join(MANAGED_WORKSPACES_FOLDER_NAME);
    match task {
        Task::Prepare(id) => stream.reply(&prepare(&root, id).await?).await,
        Task::Create(id) => {
            make_repository(git, None, &root.join(id.to_string()))
                .await
                .map_err(io::Error::other)?;
            stream.reply(&()).await
        }
        Task::Delete(id) => {
            sidekicks_std::file::remove_tree_awaited(&root.join(id.to_string())).await?;
            stream.reply(&()).await
        }
        Task::Read(id, relative) => {
            let file = tokio::task::spawn_blocking(move || {
                ManagedFile::open(&root.join(id.to_string()), &relative)
            })
            .await??;
            stream.reply(&file.is_some()).await?;
            if let Some(mut file) = file {
                let mut output = SyncIoBridge::new(stream);
                tokio::task::spawn_blocking(move || io::copy(&mut file, &mut output)).await??;
            }
            Ok(())
        }
        Task::IsFolder(id, relative) => {
            let found = checked_folder(root.join(id.to_string()), relative).await?;
            stream.reply(&found).await
        }
        Task::Watch(since) => report_changes(root, since, stream).await,
    }
}

/// A chat write or its private spool. The copy ends at the size observed at open and
/// refuses a file that changed during the read.
pub struct ManagedFile {
    source: io::Take<File>,
    facts: FileFacts,
}

impl ManagedFile {
    /// Opens a file under `folder`, including the folder itself in the no-follow walk.
    /// Missing, linked or special entries have no version. Other read errors propagate.
    pub fn open(folder: &Path, relative: &Path) -> io::Result<Option<Self>> {
        let Some((parent, path)) = reported_entry(folder, relative)? else {
            return Ok(None);
        };
        let RegularFileOpen::Opened(file) = open_regular_file(parent, &path)? else {
            return Ok(None);
        };
        Self::from_open(file)
    }

    /// Check an already selected file. Skip a shared entry and propagate any read error.
    pub fn from_open(file: File) -> io::Result<Option<Self>> {
        let Some(facts) = Self::checked_facts(&file)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            source: file.take(facts.size),
            facts,
        }))
    }

    /// The byte length used to check a tool's claim before reading any data.
    pub fn size(&self) -> u64 {
        self.facts.size
    }

    /// Restarts a checked read on the same handle, failing if it changed or cannot seek.
    pub fn rewind(&mut self) -> io::Result<()> {
        self.verify()?;
        self.source.get_mut().rewind()?;
        self.source.set_limit(self.facts.size);
        Ok(())
    }

    /// Return facts for a file with no other name, propagating a failed handle read.
    pub(crate) fn checked_facts(file: &File) -> io::Result<Option<FileFacts>> {
        let facts = file_facts_of(file)?;
        Ok((facts.link_count == 1).then_some(facts))
    }

    fn verify(&self) -> io::Result<()> {
        if file_facts_of(self.source.get_ref())? != self.facts {
            return Err(io::Error::other(
                "the chat file changed while it was being read",
            ));
        }
        Ok(())
    }
}

impl Read for ManagedFile {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let read = self.source.read(bytes)?;
        if read == 0 && !bytes.is_empty() {
            if self.source.limit() != 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.verify()?;
        }
        Ok(read)
    }
}

/// Opens one watched chat file for a blocking spool copy. No distribution starts on a late report.
pub async fn open_reported_file(
    spawner: &Spawner,
    distribution: &WslPlace,
    session_id: SessionId,
    relative_path: &str,
) -> io::Result<Option<SyncIoBridge<WslStream>>> {
    let request = Task::Read(session_id, PathBuf::from(relative_path)).request();
    let mut stream = wsl::observe(spawner, distribution, &request)
        .await?
        .ok_or(io::ErrorKind::NotConnected)?;
    Ok(stream
        .read_reply::<bool>()
        .await?
        .then(|| SyncIoBridge::new(stream)))
}

/// Checks a folder notice on the owning disk, refusing links and missing entries.
/// A disconnected guest or an unreadable path fails without starting a distribution.
pub async fn is_reported_folder(
    spawner: &Spawner,
    distribution: Option<&WslPlace>,
    session_id: SessionId,
    folder: &Path,
    relative: &str,
) -> io::Result<bool> {
    let relative = PathBuf::from(relative);
    let Some(distribution) = distribution else {
        return checked_folder(folder.to_owned(), relative).await;
    };
    let request = Task::IsFolder(session_id, relative).request();
    let mut stream = wsl::observe(spawner, distribution, &request)
        .await?
        .ok_or(io::ErrorKind::NotConnected)?;
    stream.read_reply().await
}

async fn checked_folder(folder: PathBuf, relative: PathBuf) -> io::Result<bool> {
    tokio::task::spawn_blocking(move || {
        let Some((parent, path)) = reported_entry(&folder, &relative)? else {
            return Ok(false);
        };
        sidekicks_platforms::is_folder_beneath(parent, &path)
    })
    .await?
}

// Include the chat's own directory in the no-follow walk on its native filesystem.
fn reported_entry<'a>(
    folder: &'a Path,
    relative: &Path,
) -> io::Result<Option<(&'a Path, PathBuf)>> {
    if !is_checkout_path(relative) {
        return Ok(None);
    }
    let parent = folder.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = folder.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    Ok(Some((parent, Path::new(name).join(relative))))
}

// Both tasks use the same bounded channels as the daemon. A dropped reader ends both watches.
async fn report_changes(folder: PathBuf, since: SystemTime, stream: WslStream) -> io::Result<()> {
    let (mut input, mut output) = stream.split();
    let (writes, mut reports) = mpsc::channel(1);
    let changed = Arc::new(PendingSessions::default());
    let (_watch, _failure) = ManagedWorkspaceWriteWatcher::start(
        folder.clone(),
        writes,
        Arc::clone(&changed),
        since,
        Arc::new(Mutex::new(since)),
    );
    let (counts, mut counted) = mpsc::channel(1);
    let counts = &counts;
    let counting = count_documents(folder, changed, |id, count| async move {
        counts.send((id, count)).await.is_ok()
    });
    tokio::pin!(counting);
    let mut closed = [0];
    loop {
        let notice = tokio::select! {
            read = input.read(&mut closed) => return read.map(|_| ()),
            () = &mut counting => return Ok(()),
            result = counted.recv() => match result {
                Some((id, count)) => Notice::Count(id, count),
                None => return Ok(()),
            },
            report = reports.recv() => match report {
                Some(ManagedWorkspaceReport::Write(write)) => Notice::Write(write),
                Some(ManagedWorkspaceReport::CaughtUp(_, instant)) => Notice::CaughtUp(instant),
                Some(ManagedWorkspaceReport::Replaying(_)) => {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                None => return Err(io::Error::other("the chat folder watch stopped")),
            },
        };
        output.reply(&notice).await?;
    }
}

// Open only on already running distributions and leave their idle deadline unchanged.
async fn watch_distributions(
    spawner: Spawner,
    reports: mpsc::Sender<ManagedWorkspaceReport>,
    counts: DocumentCounts,
    watermark: PathBuf,
) {
    let mut running = wsl::running_distributions(&spawner);
    let mut watches = HashMap::new();
    loop {
        {
            let places = running.borrow_and_update();
            watches.retain(|place, _| places.contains(place));
            for place in places.iter() {
                watches.entry(place.clone()).or_insert_with(|| {
                    let spawner = spawner.clone();
                    let counts = counts.clone();
                    let reports = reports.clone();
                    let watermark = path_for(&watermark, Some(place));
                    let place = place.clone();
                    AbortOnDropHandle::new(tokio::spawn(async move {
                        loop {
                            let since = read_managed_writes_watermark(&watermark).await;
                            let read = receive_changes(&spawner, &place, &reports, &counts, since);
                            match read.await {
                                Ok(()) => return,
                                Err(error) => tracing::warn!(
                                    error = &error as &(dyn Error + 'static),
                                    "chat watch disconnected, resuming from the last complete walk"
                                ),
                            }
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                    }))
                });
            }
        }
        if running.changed().await.is_err() {
            return;
        }
    }
}

async fn receive_changes(
    spawner: &Spawner,
    distribution: &WslPlace,
    reports: &mpsc::Sender<ManagedWorkspaceReport>,
    counts: &DocumentCounts,
    since: SystemTime,
) -> io::Result<()> {
    // A fast restart can replace the connection before the running set sees it leave.
    // Retry the observation until the owner drops this task or the report receiver closes.
    let mut stream = wsl::observe(spawner, distribution, &Task::Watch(since).request())
        .await?
        .ok_or(io::ErrorKind::NotConnected)?;
    if reports
        .send(ManagedWorkspaceReport::Replaying(distribution.clone()))
        .await
        .is_err()
    {
        return Ok(());
    }
    let place = Place::Wsl(distribution.clone());
    loop {
        let report = match stream.read_reply::<Notice>().await? {
            Notice::Count(id, count) => {
                counts.store(id, Some(&place), count).await;
                continue;
            }
            Notice::Write(mut write) => {
                write.distribution = Some(distribution.clone());
                ManagedWorkspaceReport::Write(write)
            }
            Notice::CaughtUp(instant) => {
                ManagedWorkspaceReport::CaughtUp(Some(distribution.clone()), instant)
            }
        };
        if reports.send(report).await.is_err() {
            return Ok(());
        }
    }
}
