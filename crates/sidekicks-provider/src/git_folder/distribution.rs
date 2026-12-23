//! Windows owns the durable start record. The active distribution reads and sweeps the names
//! on its own filesystem, where both the permission bits and sandbox mount tables are visible.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::{DistroName, WslPlace};
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{PinnedProcess, Spawner, distribution_of};
use tokio::sync::watch;

use super::leftovers::RecordedEntry;
use super::sweep::{SessionFolders, make_modules, read_entries, sweep_entries};
use crate::wsl::Request;

#[derive(Serialize, Deserialize)]
enum Task {
    Inspect {
        common: PathBuf,
        working: PathBuf,
    },
    Sweep {
        common: PathBuf,
        entries: Vec<RecordedEntry>,
    },
}

/// A reason to defer the sweep until a particular process ends or its filesystem comes online.
pub(super) enum DeferredSweep {
    /// A process on the daemon's machine.
    Local(PinnedProcess),
    /// The distribution waits on the pinned process on behalf of the Windows daemon.
    Guest(WslStream),
    /// The distribution is asleep. Cleanup resumes the next time it serves requests.
    Sleeping(WslPlace, watch::Receiver<Vec<WslPlace>>),
}

impl DeferredSweep {
    /// Waits without polling or starting a distribution. An interrupted wait keeps the record.
    pub(super) async fn wait(&mut self) -> io::Result<()> {
        match self {
            Self::Local(process) => process.wait_for_end().await,
            Self::Guest(stream) => stream.read_reply().await,
            Self::Sleeping(place, running) => {
                running
                    .wait_for(|places| places.contains(place))
                    .await
                    .map_err(io::Error::other)?;
                Ok(())
            }
        }
    }
}

/// The distribution and its path for a Windows record key, absent for a native checkout.
pub(super) fn guest(path: &Path) -> io::Result<Option<(WslPlace, PathBuf)>> {
    let Some(location) = distribution_of(path) else {
        return Ok(None);
    };
    let distro = DistroName::new(location.distro).ok_or(io::ErrorKind::InvalidInput)?;
    Ok(Some((WslPlace { distro }, location.linux_path.into())))
}

/// Reads the original entries. The caller acknowledges only after writing the record, so a
/// disconnected Windows daemon cannot leave an unrecorded submodule directory behind.
pub(super) async fn inspect(
    spawner: &Spawner,
    place: &WslPlace,
    common: PathBuf,
    working: &Path,
) -> io::Result<(Vec<RecordedEntry>, WslStream)> {
    let Some((working_place, working)) = guest(working)? else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if working_place != *place {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut stream = wsl::open(spawner, place, &Request::GitFolder).await?;
    stream.reply(&Task::Inspect { common, working }).await?;
    Ok((stream.read_reply().await?, stream))
}

/// Sweeps on a live distribution only. Absence or a failed request keeps the start record.
pub(super) async fn sweep(
    spawner: &Spawner,
    place: &WslPlace,
    common: PathBuf,
    entries: Vec<RecordedEntry>,
) -> io::Result<Option<DeferredSweep>> {
    let running = wsl::running_distributions(spawner);
    let is_running = running.borrow().contains(place);
    if !is_running {
        return Ok(Some(DeferredSweep::Sleeping(place.clone(), running)));
    }
    let mut stream = wsl::observe(spawner, place, &Request::GitFolder)
        .await?
        .ok_or(io::ErrorKind::NotConnected)?;
    stream.reply(&Task::Sweep { common, entries }).await?;
    let held = stream.read_reply::<bool>().await?;
    Ok(held.then_some(DeferredSweep::Guest(stream)))
}

/// Runs one Git folder operation on the distribution's disk. A disconnected client cannot
/// authorize creating a new directory, and a failed sweep never acknowledges completion.
pub(crate) async fn serve(mut stream: WslStream) -> io::Result<()> {
    match stream.read_reply::<Task>().await? {
        Task::Inspect { common, working } => {
            let folders = SessionFolders {
                git_common_folder: common,
                working_directory: working,
            };
            let entries = read_entries(&folders).await.map_err(io::Error::other)?;
            stream.reply(&entries).await?;
            stream.read_reply::<()>().await?;
            make_modules(&folders.git_common_folder)
                .await
                .map_err(io::Error::other)?;
            stream.reply(&()).await
        }
        Task::Sweep { common, entries } => {
            let holder = sweep_entries(common, entries)
                .await
                .map_err(io::Error::other)?;
            stream.reply(&holder.is_some()).await?;
            if let Some(process) = holder {
                process.wait_for_end().await?;
                stream.reply(&()).await?;
            }
            Ok(())
        }
    }
}
