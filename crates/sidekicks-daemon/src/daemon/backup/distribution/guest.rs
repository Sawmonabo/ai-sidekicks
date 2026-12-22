//! Enumerate only ordinary files and directories. A restore builds a private tree before
//! bringing the destination level, so a broken channel never publishes a partial file.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Component, Path};

use serde_json::Value;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{
    RegularFileOpen, Spawner, create_missing_private_folders, create_new_file, file_mode_of,
    open_regular_file,
};
use sidekicks_session::checkpoints::volume_folders::{VolumeFolderState, read_volume_folder_state};
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_std::file::time_precision::probe_time_precision;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::backup_mirror::bring_level;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

use super::{CHUNK_BYTES, Entry, Request, Root, Work, chunk_size};

/// Serves a single mirrored root over its own flow-controlled stream.
pub(crate) async fn serve(
    spawner: &Spawner,
    arguments: Value,
    mut stream: WslStream,
) -> io::Result<()> {
    let Request(work) = serde_json::from_value(arguments)?;
    let folders = wsl::guest_folders(spawner)?.clone();
    tokio::task::spawn_blocking(move || {
        Handle::current().block_on(async move {
            match work {
                Work::Read(root, volume) => {
                    let mut source = root.resolve(&folders)?;
                    if let Some(volume) = volume {
                        if !matches!(&root, Root::Clones(_, id) if id == &volume.volume_id)
                            || !matches!(
                                read_volume_folder_state(&volume)?,
                                VolumeFolderState::Mounted { is_present: true }
                            )
                        {
                            return Err(io::Error::other(
                                "the checkpoint volume changed during backup",
                            ));
                        }
                        source = volume.folder.as_str().into();
                    }
                    check_location(&source).await?;
                    let present = fs::symlink_metadata(&source).none_if_missing()?.is_some();
                    stream.reply(&present).await?;
                    if present {
                        send_tree(&source, &mut stream).await?;
                    }
                    Ok(())
                }
                Work::Check(root) => {
                    let destination = root.resolve(&folders)?;
                    check_location(&destination).await?;
                    let mut ancestor = destination.as_path();
                    while fs::symlink_metadata(ancestor).none_if_missing()?.is_none() {
                        ancestor = ancestor.parent().ok_or_else(|| {
                            io::Error::other("a distribution backup folder has no writable parent")
                        })?;
                    }
                    tempfile::NamedTempFile::new_in(ancestor)?.close()?;
                    stream.reply(&()).await
                }
                Work::Write(root) => {
                    let destination = root.resolve(&folders)?;
                    check_location(&destination).await?;
                    let staging = tempfile::tempdir_in(&folders.data)?;
                    receive_tree(staging.path(), &mut stream).await?;
                    let parent = destination.parent().expect("a backup root has a parent");
                    create_missing_private_folders(parent)?;
                    check_location(&destination).await?;
                    let report = bring_level(
                        staging.path(),
                        &destination,
                        probe_time_precision(parent)?,
                        &CancellationToken::new(),
                    )
                    .map_err(io::Error::other)?;
                    if !report.skipped_folders.is_empty() {
                        return Err(io::Error::other(
                            "a distribution folder could not be restored",
                        ));
                    }
                    staging.close()?;
                    stream.reply(&()).await
                }
            }
        })
    })
    .await?
}

async fn check_location(path: &Path) -> io::Result<()> {
    if resolve_real_location(path).await? != path {
        return Err(io::Error::other(
            "a distribution backup folder goes through a link",
        ));
    }
    Ok(())
}

async fn send_tree(source: &Path, stream: &mut WslStream) -> io::Result<()> {
    let mut buffer = vec![0; CHUNK_BYTES];
    for item in WalkDir::new(source).follow_root_links(false) {
        let item = item?;
        if item.depth() == 0 {
            if !item.file_type().is_dir() {
                return Err(io::Error::other(
                    "the distribution backup root is not a directory",
                ));
            }
            continue;
        }
        let relative = item.path().strip_prefix(source).map_err(io::Error::other)?;
        let mut file = if item.file_type().is_file() {
            let RegularFileOpen::Opened(file) = open_regular_file(source, relative)? else {
                return Err(io::Error::other(
                    "a distribution file changed during backup",
                ));
            };
            Some(file)
        } else if item.file_type().is_dir() {
            None
        } else {
            continue;
        };
        let metadata = match &file {
            Some(file) => file.metadata()?,
            None => item.metadata()?,
        };
        let entry = Entry {
            relative: relative
                .to_str()
                .ok_or_else(|| io::Error::other("a distribution file name is not UTF-8"))?
                .to_owned(),
            size: file.as_ref().map(|_| metadata.len()),
            mode: file
                .as_ref()
                .map(file_mode_of)
                .transpose()?
                .unwrap_or_default(),
            modified: metadata.modified()?,
        };
        stream.reply(&Some(entry)).await?;
        if let Some(file) = &mut file
            && stream.read_reply::<bool>().await?
        {
            let mut remaining = metadata.len();
            while remaining > 0 {
                let count = chunk_size(remaining);
                file.read_exact(&mut buffer[..count])?;
                stream.write_all(&buffer[..count]).await?;
                remaining -= count as u64;
            }
        }
    }
    stream.reply(&None::<Entry>).await
}

async fn receive_tree(staging: &Path, stream: &mut WslStream) -> io::Result<()> {
    let mut buffer = vec![0; CHUNK_BYTES];
    while let Some(entry) = stream.read_reply::<Option<Entry>>().await? {
        let relative = Path::new(&entry.relative);
        if entry.relative.is_empty()
            || !relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(io::Error::other(
                "a distribution backup path leaves its folder",
            ));
        }
        let path = staging.join(relative);
        if let Some(mut remaining) = entry.size {
            let mut file = create_new_file(&path, entry.mode & 0o777)?;
            while remaining > 0 {
                let count = chunk_size(remaining);
                stream.read_exact(&mut buffer[..count]).await?;
                file.write_all(&buffer[..count])?;
                remaining -= count as u64;
            }
            file.set_modified(entry.modified)?;
        } else {
            fs::create_dir(&path)?;
        }
    }
    Ok(())
}
