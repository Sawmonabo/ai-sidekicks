//! Enumerate only ordinary files and directories. A restore builds a private tree before
//! exchanging any live files. The host's durable decision covers all its guests.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};

use serde_json::Value;
use sidekicks_contracts::wire::id::UuidTextForm;
use sidekicks_platforms::wsl::{self, GuestFolders, WslStream};
use sidekicks_platforms::{
    DirectoryIdentity, HeldFolder, RegularFileOpen, Spawner, create_new_file,
    create_new_private_folder, file_mode_of, flush_folder, open_regular_file,
};
use sidekicks_provider::account::credential_home::marks::read_minted_homes;
use sidekicks_provider::account::credential_home::{
    StagedFolder, check_managed_home, guest_home_present, home_path,
};
use sidekicks_recovery::database_file::restore::{
    RestoreChange, RestoreFiles, RestoreReplacement, check_restore_destination, check_restore_path,
};
use sidekicks_session::checkpoints::volume_folders::read_volume_folder;
use sidekicks_std::file::atomic_write::write_and_flush;
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::backup_mirror::MirrorDirectory;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::runtime::Handle;
use walkdir::WalkDir;

use super::{
    BackupSource, CHUNK_BYTES, Checked, Entry, Request, Restore, Root, Target, Work, chunk_size,
};
use crate::daemon::backup::roots::{account_folder, clone_source};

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
                    let selected = match (&root, volume) {
                        (Root::Clones(..), Some(volume)) if root == Root::clones(&volume) => {
                            let mut names = BTreeSet::new();
                            loop {
                                let chunk = stream.read_reply::<Vec<UuidTextForm>>().await?;
                                if chunk.is_empty() {
                                    break;
                                }
                                names.extend(chunk);
                            }
                            let Some(selection) = clone_source(
                                root.storage(&folders),
                                &source,
                                &volume,
                                names.into(),
                                read_volume_folder(&volume)?,
                            )?
                            else {
                                return stream.reply(&BackupSource::Missing).await;
                            };
                            selection.path().clone_into(&mut source);
                            Some(selection)
                        }
                        (Root::Conversations { account, .. }, None) => {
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
                        (Root::Workspaces, None) => None,
                        _ => return Err(io::ErrorKind::InvalidData.into()),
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
                Work::Check(root, owner) => {
                    let data = root.storage(&folders);
                    let destination = root.resolve(&folders)?;
                    let storage = DirectoryIdentity::read(data)?;
                    if storage.is_ambiguous() {
                        return Err(io::ErrorKind::Unsupported.into());
                    }
                    let missing_profile = check_owner(&root, &folders, owner)?;
                    check_restore_path(data, &destination)?;
                    check_location(&destination).await?;
                    Restore::check_contents(data, &destination)?;
                    check_restore_destination(data, &destination, true)?;
                    if DirectoryIdentity::read(data)? != storage
                        || check_owner(&root, &folders, owner)? != missing_profile
                    {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    stream
                        .reply(&Checked {
                            storage,
                            missing_profile,
                        })
                        .await
                }
                Work::Stage(target, id) => {
                    let data = target.storage(&folders)?;
                    let destination = target.destination(&folders)?;
                    check_restore_path(data, &destination)?;
                    if check_owner(&target.root, &folders, target.owner)? != target.missing_profile
                    {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    check_restore_destination(data, &destination, true)?;
                    let stage = data.join(format!(".restore-{id:016x}"));
                    create_new_private_folder(&stage)?;
                    let replacement = RestoreReplacement::tree(data, destination.clone(), &stage);
                    replacement.mark_staging_folder()?;
                    let lock = fs::File::create_new(stage.join("lock"))?;
                    lock.try_lock().map_err(io::Error::other)?;
                    let pending_profile = if target.missing_profile && !target.profile {
                        Some(target.owner.ok_or(io::ErrorKind::InvalidData)?.identity())
                    } else {
                        None
                    };
                    replacement.plan(pending_profile)?;
                    let next = replacement.staged_tree();
                    create_new_private_folder(next)?;
                    let selected = if target.profile {
                        check_restore_destination(data, &destination, true)?;
                        flush_folder(next)?;
                        Some(StagedFolder::for_restore(&destination, next)?)
                    } else {
                        receive_tree(next, &mut stream).await?;
                        None
                    };
                    flush_folder(&stage)?;
                    flush_folder(data)?;
                    drop(lock);
                    match selected {
                        Some(folder) => stream.reply(&folder).await,
                        None => stream.reply(&()).await,
                    }
                }
                Work::Change(target, id, change) => {
                    let data = target.storage(&folders)?;
                    let stage = data.join(format!(".restore-{id:016x}"));
                    if matches!(change, RestoreChange::Discard)
                        && !RestoreReplacement::needs_discard(data, &stage)?
                    {
                        return stream.reply(&()).await;
                    }
                    let destination = target.destination(&folders)?;
                    let replacement = RestoreReplacement::tree(data, destination.clone(), &stage);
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
                        RestoreChange::Publish | RestoreChange::Verify | RestoreChange::Discard => {
                        }
                    }
                    let held = target.hold(
                        &folders,
                        &replacement,
                        &destination,
                        change,
                        canceled.try_exists()?,
                    )?;
                    if matches!(change, RestoreChange::Publish) {
                        Restore::check_contents(data, &destination)?;
                    }
                    replacement.change(change)?;
                    if let Some((held, path)) = held {
                        if target.profile && matches!(change, RestoreChange::Rollback) {
                            held.require_named_entry(replacement.staged_tree())?;
                        } else {
                            held.require_named_entry(&path)?;
                        }
                    }
                    drop(lock);
                    stream.reply(&()).await
                }
            }
        })
    })
    .await?
}

// A conversation child may use only a previously registered guest home. The
// mounted native account and the guest profile are checked independently.
fn check_owner(
    root: &Root,
    folders: &GuestFolders,
    owner: Option<StagedFolder>,
) -> io::Result<bool> {
    let Root::Conversations {
        provider,
        account: Some(account),
        ..
    } = root
    else {
        return Ok(false);
    };
    let descriptor =
        crate::provider_table::descriptor_of(provider).ok_or(io::ErrorKind::InvalidData)?;
    let mounted = &folders.mounted_data;
    check_managed_home(
        mounted,
        account,
        &home_path(mounted, account),
        Some(descriptor),
    )?;
    let data = &folders.data;
    if let Some(owner) = owner
        && guest_home_present(data, account, owner)?
    {
        return Ok(false);
    }
    if check_managed_home(data, account, &home_path(data, account), None)?
        || read_minted_homes(data)?
            .iter()
            .any(|mark| mark.account_id == *account)
    {
        return Err(io::Error::other(
            "the distribution profile has no matching owner",
        ));
    }
    Ok(true)
}

impl Target {
    fn storage<'a>(&self, folders: &'a GuestFolders) -> io::Result<&'a Path> {
        let data = self.root.storage(folders);
        if folders.data != Path::new(&wsl::data_path(&self.runtime.home))
            || self.storage.is_ambiguous()
            || DirectoryIdentity::read(data)? != self.storage
        {
            return Err(io::Error::other(
                "the distribution storage changed during restore",
            ));
        }
        Ok(data)
    }

    fn destination(&self, folders: &GuestFolders) -> io::Result<PathBuf> {
        let child = self.root.resolve(folders)?;
        if self.profile {
            let id = self.account().ok_or(io::ErrorKind::InvalidData)?;
            if !self.missing_profile {
                return Err(io::ErrorKind::InvalidData.into());
            }
            return Ok(home_path(&folders.data, id));
        }
        Ok(child)
    }

    fn hold(
        &self,
        folders: &GuestFolders,
        replacement: &RestoreReplacement,
        destination: &Path,
        change: RestoreChange,
        canceled: bool,
    ) -> io::Result<Option<(HeldFolder, PathBuf)>> {
        if matches!(change, RestoreChange::Discard) && replacement.discarding()? {
            return Ok(None);
        }
        if matches!(change, RestoreChange::Discard | RestoreChange::Rollback)
            && !replacement.started()?
        {
            return Ok(None);
        }
        check_restore_path(self.storage(folders)?, destination)?;
        let Some(id) = self.account() else {
            return Ok(None);
        };
        let next = replacement.staged_tree();
        let owner = self.owner.ok_or(io::ErrorKind::InvalidData)?;
        if self.profile && next.try_exists()? {
            owner.check_restore(destination, next)?;
            if matches!(change, RestoreChange::Publish) {
                return Ok(Some((HeldFolder::open(next)?, destination.to_owned())));
            }
            return Ok(None);
        }
        if self.missing_profile
            && !self.profile
            && (matches!(change, RestoreChange::Rollback) || canceled)
            && next.try_exists()?
            && !replacement.has_previous()?
        {
            // A repeated rollback may find its parent already back in staging.
            return Ok(None);
        }
        let path = home_path(&folders.data, id);
        let held = HeldFolder::open(&path)?;
        if check_owner(&self.root, folders, Some(owner))? {
            return Err(io::ErrorKind::NotFound.into());
        }
        if self.profile
            && matches!(change, RestoreChange::Rollback)
            && fs::read_dir(&path)?.next().transpose()?.is_some()
        {
            return Err(io::ErrorKind::DirectoryNotEmpty.into());
        }
        held.require_named_entry(&path)?;
        Ok(Some((held, path)))
    }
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
    if let Some(clones) = directory.filter(|selected| selected.is_clone_folder()) {
        for name in clones.clone_names()? {
            let name = name?;
            send_entry(
                source,
                directory,
                Path::new(&name),
                None,
                stream,
                &mut buffer,
            )
            .await?;
        }
    } else {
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
            let folder = if item.file_type().is_dir() {
                Some(item.metadata()?)
            } else if item.file_type().is_file() {
                None
            } else {
                continue;
            };
            send_entry(source, directory, relative, folder, stream, &mut buffer).await?;
        }
    }
    // The host prunes and commits this tree only after this final message.
    if let Some(directory) = directory {
        directory.check_mounts()?;
    }
    stream.reply(&None::<Entry>).await
}

async fn send_entry(
    source: &Path,
    directory: Option<&MirrorDirectory>,
    relative: &Path,
    folder: Option<fs::Metadata>,
    stream: &mut WslStream,
    buffer: &mut [u8],
) -> io::Result<()> {
    let mut checked = None;
    let mut file = None;
    let metadata = if let Some(folder) = folder {
        folder
    } else {
        let opened = if let Some(directory) = directory {
            let Some((selected, file, facts)) = directory.open(relative)? else {
                return Ok(());
            };
            checked = Some((selected, facts));
            file
        } else {
            let RegularFileOpen::Opened(file) = open_regular_file(source, relative)? else {
                return Err(io::Error::other(
                    "a distribution file changed during backup",
                ));
            };
            file
        };
        let metadata = opened.metadata()?;
        file = Some(opened);
        metadata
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
    Ok(())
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
