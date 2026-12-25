//! Enumerate only ordinary files and directories. A restore builds a private tree before
//! exchanging any live files. The host's durable decision covers all its guests.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Component, Path};

use serde_json::Value;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{
    RegularFileOpen, Spawner, create_new_file, create_new_private_folder, file_mode_of,
    flush_folder, open_regular_file,
};
use sidekicks_provider::account::credential_home::guest_home_present;
use sidekicks_recovery::database_file::restore::{
    RestoreChange, RestoreReplacement, check_restore_path,
};
use sidekicks_session::checkpoints::volume_folders::{VolumeFolderState, read_volume_folder_state};
use sidekicks_std::file::atomic_write::write_and_flush;
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::backup_mirror::MirrorDirectory;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::runtime::Handle;
use walkdir::WalkDir;

use super::{BackupSource, CHUNK_BYTES, Entry, Request, Root, Work, chunk_size};
use crate::daemon::backup::roots::account_folder;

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
                Work::Read {
                    root,
                    volume,
                    owner,
                } => {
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
                    let selected = match &root {
                        Root::Conversations { account, .. } => {
                            let Some(selection) = MirrorDirectory::select(&folders.data, &source)?
                            else {
                                return stream.reply(&BackupSource::OwnerMissing).await;
                            };
                            if let Some(id) = account {
                                let home = account_folder(&folders.data, id)
                                    .ok_or(io::ErrorKind::InvalidData)?;
                                let owner = owner.ok_or(io::ErrorKind::InvalidData)?;
                                if !guest_home_present(&folders.data, id, owner)? {
                                    return stream.reply(&BackupSource::OwnerMissing).await;
                                }
                                selection.require_owner(&home, owner.identity())?;
                            }
                            Some(selection)
                        }
                        Root::Workspaces | Root::Clones(..) => None,
                    };
                    check_location(&source).await?;
                    let present = fs::symlink_metadata(&source).none_if_missing()?.is_some();
                    if let Some(directory) = &selected {
                        directory.check()?;
                    }
                    if present {
                        stream.reply(&BackupSource::Present).await?;
                        send_tree(&source, selected.as_ref(), &mut stream).await?;
                    } else {
                        stream.reply(&BackupSource::Missing).await?;
                    }
                    Ok(())
                }
                Work::Check(root) => {
                    let destination = root.resolve(&folders)?;
                    check_restore_path(root.storage(&folders), &destination)?;
                    check_location(&destination).await?;
                    crate::data_acts::erase::storage::check_folder_contents(
                        root.storage(&folders),
                        vec![destination.clone()],
                    )?;
                    let mut ancestor = destination.as_path();
                    while fs::symlink_metadata(ancestor).none_if_missing()?.is_none() {
                        ancestor = ancestor.parent().ok_or_else(|| {
                            io::Error::other("a distribution backup folder has no writable parent")
                        })?;
                    }
                    tempfile::NamedTempFile::new_in(ancestor)?.close()?;
                    stream.reply(&()).await
                }
                Work::Stage(root, id) => {
                    let data = root.storage(&folders);
                    let destination = root.resolve(&folders)?;
                    check_restore_path(data, &destination)?;
                    let stage = data.join(format!(".restore-{id:016x}"));
                    create_new_private_folder(&stage)?;
                    let replacement = RestoreReplacement::tree(data, destination, &stage);
                    replacement.mark_staging_folder()?;
                    let lock = fs::File::create_new(stage.join("lock"))?;
                    lock.try_lock().map_err(io::Error::other)?;
                    create_new_private_folder(replacement.staged_tree())?;
                    receive_tree(replacement.staged_tree(), &mut stream).await?;
                    flush_folder(&stage)?;
                    flush_folder(data)?;
                    drop(lock);
                    stream.reply(&()).await
                }
                Work::Change(root, id, change) => {
                    let data = root.storage(&folders);
                    let destination = root.resolve(&folders)?;
                    let stage = data.join(format!(".restore-{id:016x}"));
                    let replacement = RestoreReplacement::tree(data, destination.clone(), &stage);
                    if matches!(change, RestoreChange::Discard) && !replacement.needs_discard()? {
                        return stream.reply(&()).await;
                    }
                    // A disconnected request may still be finishing a rename in this guest.
                    // Never race it with a rollback on a replacement channel.
                    let lock_file = stage.join("lock");
                    check_restore_path(data, &lock_file)?;
                    let lock = fs::File::options()
                        .create(matches!(change, RestoreChange::Discard))
                        .truncate(false)
                        .read(true)
                        .write(true)
                        .open(lock_file)?;
                    lock.try_lock().map_err(io::Error::other)?;
                    // An earlier request can also be queued before this lock. Fence off a
                    // late publish as soon as rollback has started, even for an untouched tree.
                    let canceled = stage.join("canceled");
                    match change {
                        RestoreChange::Rollback => {
                            write_and_flush(&canceled, b"", 0o600).map_err(io::Error::other)?;
                        }
                        RestoreChange::Publish if canceled.try_exists()? => {
                            return Err(io::Error::other("the restore has been rolled back"));
                        }
                        RestoreChange::Publish | RestoreChange::Discard => {}
                    }
                    if matches!(change, RestoreChange::Publish) {
                        crate::data_acts::erase::storage::check_folder_contents(
                            data,
                            vec![destination.clone()],
                        )?;
                    }
                    replacement.change(change)?;
                    drop(lock);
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

async fn send_tree(
    source: &Path,
    directory: Option<&MirrorDirectory>,
    stream: &mut WslStream,
) -> io::Result<()> {
    let mut buffer = vec![0; CHUNK_BYTES];
    for item in WalkDir::new(source).follow_root_links(false) {
        let item = item?;
        if let Some(directory) = directory {
            directory.check()?;
        }
        if item.depth() == 0 {
            if !item.file_type().is_dir() {
                return Err(io::Error::other(
                    "the distribution backup root is not a directory",
                ));
            }
            continue;
        }
        let relative = item.path().strip_prefix(source).map_err(io::Error::other)?;
        let mut checked = None;
        let mut file = if item.file_type().is_file() {
            if let Some(directory) = directory {
                let (file, facts) = directory.open(relative)?;
                checked = Some((directory, facts));
                Some(file)
            } else {
                let RegularFileOpen::Opened(file) = open_regular_file(source, relative)? else {
                    return Err(io::Error::other(
                        "a distribution file changed during backup",
                    ));
                };
                Some(file)
            }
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
        if let (Some((directory, facts)), Some(file)) = (checked, file) {
            directory.check_file(relative, &file, facts)?;
        }
    }
    // The host prunes and commits this tree only after this final message.
    if let Some(directory) = directory {
        directory.check_mounts()?;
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
            file.sync_all()?;
        } else {
            fs::create_dir(&path)?;
        }
    }
    for entry in WalkDir::new(staging).contents_first(true) {
        let entry = entry?;
        if entry.file_type().is_dir() {
            flush_folder(entry.path())?;
        }
    }
    Ok(())
}
