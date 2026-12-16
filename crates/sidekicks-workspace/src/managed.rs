//! Chat folders, their write watches and the operations that run where the folder lives.

use std::collections::HashMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{
    Spawner,
    wsl::{self, WslStream},
};
use sidekicks_std::file::real_location::resolve_real_path;
use sidekicks_std::missing_entry::MissingEntry as _;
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
use crate::git::process::GitRunner;
use crate::wsl::{Request, Work};

pub mod service;
pub mod watermark;
pub mod write_watcher;

/// Only a chat's id can name a folder to create or remove.
#[derive(Serialize, Deserialize)]
pub(crate) enum Task {
    Prepare(SessionId),
    Create(SessionId),
    Delete(SessionId),
    Read(SessionId, PathBuf),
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
            let file = open_entry(&root.join(id.to_string()), &relative)
                .await
                .none_if_missing()?;
            stream.reply(&file.is_some()).await?;
            if let Some(mut file) = file {
                tokio::io::copy(&mut file, &mut stream).await?;
            }
            Ok(())
        }
        Task::Watch(since) => report_changes(root, since, stream).await,
    }
}

async fn open_entry(root: &Path, relative: &Path) -> io::Result<tokio::fs::File> {
    if !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let root = resolve_real_path(root).await?;
    let path = resolve_real_path(&root.join(relative)).await?;
    if !path.starts_with(&root) || !tokio::fs::metadata(&path).await?.is_file() {
        return Err(io::ErrorKind::NotFound.into());
    }
    tokio::fs::File::open(path).await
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
            read=input.read(&mut closed)=>return read.map(|_|()),
            ()=&mut counting=>return Ok(()),
            result=counted.recv()=>match result{
                Some((id,count))=>Notice::Count(id,count),
                None=>return Ok(()),
            },
            report=reports.recv()=>match report {
                Some(ManagedWorkspaceReport::Write(write))=>Notice::Write(write),
                Some(ManagedWorkspaceReport::CaughtUp(_,instant))=>Notice::CaughtUp(instant),
                None=>return Err(io::Error::other("the chat folder watch stopped")),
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
                watches.entry(place.clone()).or_insert_with(||{
                    let spawner=spawner.clone();
                    let counts=counts.clone();
                    let reports=reports.clone();
                    let watermark=path_for(&watermark,Some(place));
                    let place=place.clone();
                    AbortOnDropHandle::new(tokio::spawn(async move{
                        loop {
                            let since=read_managed_writes_watermark(&watermark).await;
                            match receive_changes(&spawner,&place,&reports,&counts,since).await {
                                Ok(())=>return,
                                Err(error)=>tracing::warn!(%error,"the chat folder watch disconnected; resuming from its last complete walk"),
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
    let Some(mut stream) =
        wsl::observe(spawner, distribution, &Task::Watch(since).request()).await?
    else {
        return Ok(());
    };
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
