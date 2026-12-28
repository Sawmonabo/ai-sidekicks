//! Bind the display to the checkout, HEAD, index and working file observations.
//! Never ask Git to stage a working file or walk inside an ignored directory.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use ignore::WalkBuilder;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::transfer::{
    WorkspaceTransferFile, WorkspaceTransferPreview, WorkspaceTransferSelection,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::{HeldFolder, PathRules, entry_identity};
use sidekicks_std::file::clone_or_copy::CopyRoot;

use super::{
    Content, INDEX, INVENTORY, Inventory, TransferError, WorkingFile, destination_head, files,
    objects,
};
use crate::git::GIT_ENTRY_NAME;
use crate::git::process::{GitError, GitRunner};
use crate::git::worktree::risks::{hidden_changes, read_unpushed_commit_count};
use crate::git::worktree::uncommitted::{Change, IgnoredFiles, visit_changes};

pub(super) struct Scan {
    pub(super) preview: WorkspaceTransferPreview,
    head: Option<GitObjectId>,
    index: Vec<u8>,
    can_capture: bool,
}

fn path_of(name: &[u8]) -> Result<FilesystemPath, GitError> {
    let path =
        std::str::from_utf8(name).map_err(|error| GitError::PathText(io::Error::other(error)))?;
    FilesystemPath::new(path.to_owned())
        .map_err(|error| GitError::PathText(io::Error::other(error)))
}

pub(super) async fn scan(
    git: &GitRunner,
    root: &Path,
    is_git: bool,
) -> Result<Scan, TransferError> {
    let mut can_capture = true;
    let (head, index, local_commits, mut entries) = if is_git {
        let head = destination_head(git, None, root).await?;
        let index = objects::index(git, root).await?;
        let count = read_unpushed_commit_count(git, None, root, Some(&head))
            .await
            .map_err(io::Error::other)?;
        let mut names = BTreeMap::new();
        visit_changes(
            git,
            None,
            root,
            IgnoredFiles::Listed,
            |name, original, row| {
                let key = path_of(name)?;
                if original
                    && matches!(
                        row,
                        Change::Tracked { index: b'C', .. } | Change::Tracked { working: b'C', .. }
                    )
                {
                    return Ok(());
                }
                let entry = names.entry(key.clone()).or_insert_with(|| new_entry(key));
                match row {
                    Change::Ignored | Change::Untracked => {
                        entry.ignored =
                            matches!(row, Change::Ignored) || entry.path.as_str().ends_with('/');
                        entry.untracked = !entry.ignored;
                    }
                    Change::Tracked { index, working } => {
                        // Intent-to-add has no staged blob to restore. Never turn it into
                        // a staged empty file on the receiving computer.
                        can_capture &= !(index == b'.' && working == b'A');
                        entry.staged |= index != b'.';
                        entry.unstaged |= working != b'.';
                        entry.deleted |= original || index == b'D' || working == b'D';
                    }
                    Change::Unmerged => {
                        can_capture = false;
                        entry.staged = true;
                        entry.unstaged = true;
                    }
                }
                Ok(())
            },
        )
        .await?;
        if can_capture {
            hidden_changes(git, root, &index, |name, deleted| {
                let key = path_of(name)?;
                let entry = names.entry(key.clone()).or_insert_with(|| new_entry(key));
                entry.unstaged = true;
                entry.deleted |= deleted;
                Ok(())
            })
            .await?;
        }
        (
            Some(head),
            index,
            count,
            names.into_values().collect::<Vec<_>>(),
        )
    } else {
        let path = root.to_owned();
        let names = tokio::task::spawn_blocking(move || plain(&path)).await??;
        (None, Vec::new(), SafeInt::ZERO, names)
    };
    entries.sort_unstable_by(|a, b| {
        a.path
            .as_str()
            .encode_utf16()
            .cmp(b.path.as_str().encode_utf16())
    });
    let root = root.to_owned();
    let mut hash = Sha256::new();
    if let Some(head) = &head {
        hash.update(head.as_str());
    }
    hash.update(Sha256::digest(&index));
    let preview = tokio::task::spawn_blocking(move || {
        let held = HeldFolder::open(&root)?;
        hash.update(held.identity()?.to_string());
        for entry in &mut entries {
            if entry.untracked
                && !entry_identity(&root.join(files::relative(&entry.path)?))?
                    .metadata
                    .is_file()
            {
                entry.untracked = false;
                entry.ignored = true;
            }
            for flag in [
                entry.staged,
                entry.unstaged,
                entry.untracked,
                entry.ignored,
                entry.deleted,
            ] {
                hash.update([u8::from(flag)]);
            }
            hash.update(entry.path.as_str());
            hash.update([0]);
            if !entry.ignored {
                let relative = files::relative(&entry.path)?;
                if let Some((file, facts)) = files::open(&root, relative)? {
                    hash.update(facts.identity.to_string());
                    hash.update(facts.size.to_le_bytes());
                    hash.update(facts.changed.to_le_bytes());
                    hash.update(facts.modified.to_le_bytes());
                    if !entry.untracked {
                        hash.update(files::digest(file, facts)?.as_str());
                    }
                }
            }
        }
        held.require_named_entry(&root)?;
        Ok::<_, TransferError>(WorkspaceTransferPreview {
            git: is_git,
            local_commits,
            files: entries,
            revision: files::hex(&hash.finalize()),
        })
    })
    .await??;
    if json_utf8_byte_length(&preview)? > MAX_MESSAGE_BYTES {
        return Err(TransferError::Unsupported);
    }
    Ok(Scan {
        preview,
        index,
        head,
        can_capture,
    })
}

fn new_entry(path: FilesystemPath) -> WorkspaceTransferFile {
    WorkspaceTransferFile {
        path,
        staged: false,
        unstaged: false,
        deleted: false,
        ignored: false,
        untracked: false,
    }
}

fn plain(root: &Path) -> Result<Vec<WorkspaceTransferFile>, TransferError> {
    let mut entries = Vec::new();
    let mut excluded = BTreeSet::new();
    let git_name = std::ffi::OsStr::new(GIT_ENTRY_NAME);
    let walk = WalkBuilder::new(root)
        .hidden(false)
        .parents(false)
        .require_git(false)
        .git_global(false)
        .git_exclude(false)
        .follow_links(false)
        .filter_entry(move |entry| !entry.file_name().eq_ignore_ascii_case(git_name))
        .build();
    let relative = |path: &Path| -> Result<FilesystemPath, TransferError> {
        let name = path.strip_prefix(root).map_err(io::Error::other)?;
        if name.to_str().is_none() {
            return Err(TransferError::Unsupported);
        }
        Ok(FilesystemPath::new(PathRules::NATIVE.posix_form(name)).map_err(io::Error::other)?)
    };
    for entry in walk {
        let entry = entry.map_err(io::Error::other)?;
        if let Some(error) = entry.error() {
            return Err(io::Error::other(error.to_string()).into());
        }
        excluded.remove(entry.path());
        if entry.depth() == 0 || entry.file_type().is_some_and(|kind| kind.is_dir()) {
            // Only enumerate the entries of a folder the ignore walker admitted. A name that
            // the walker skips remains excluded, without opening it or descending inside.
            for child in std::fs::read_dir(entry.path())? {
                let child = child?;
                if !child.file_name().eq_ignore_ascii_case(git_name) {
                    excluded.insert(child.path());
                }
            }
        } else {
            let mut file = new_entry(relative(entry.path())?);
            file.untracked = true;
            entries.push(file);
        }
    }
    for path in excluded {
        let mut file = new_entry(relative(&path)?);
        file.ignored = true;
        entries.push(file);
    }
    Ok(entries)
}

pub(super) async fn freeze(
    git: &GitRunner,
    root: &Path,
    is_git: bool,
    selection: &WorkspaceTransferSelection,
    destination: Option<&GitObjectId>,
    payload: &Path,
) -> Result<(), TransferError> {
    let Scan {
        preview,
        head,
        index,
        can_capture,
    } = scan(git, root, is_git).await?;
    if !can_capture {
        return Err(TransferError::Unsupported);
    }
    if preview.revision != selection.revision {
        return Err(TransferError::Changed);
    }
    let mut selected: BTreeSet<_> = selection.files.iter().cloned().collect();
    if selected.len() != selection.files.len() {
        return Err(TransferError::Invalid);
    }
    let mut staged = BTreeSet::new();
    let mut paths = objects::parse_index(&index)?;
    for entry in preview.files {
        if entry.ignored {
            continue;
        }
        if entry.staged
            && let Some(Some((object, _))) = paths.get(&entry.path)
        {
            staged.insert(object.clone());
        }
        if entry.untracked && selected.remove(&entry.path) {
            paths.insert(entry.path, None);
        }
    }
    if !selected.is_empty() {
        return Err(TransferError::Changed);
    }
    let mut inventory = Inventory {
        head,
        pack: None,
        files: Vec::new(),
        lfs: Vec::new(),
    };
    if let Some(head) = &inventory.head {
        inventory.pack = objects::pack(git, root, payload, head, destination, staged).await?;
        files::write(payload, INDEX, index).await?;
    }
    let blobs = objects::blobs(git, root, &paths).await?;
    let source = root.to_owned();
    let destination = payload.to_owned();
    let lfs = if blobs.lfs.is_empty() {
        None
    } else {
        Some(
            crate::git::worktree::kept_copy::saved_state::lfs_store(git, root)
                .await
                .map_err(io::Error::other)?,
        )
    };
    let inventory = tokio::task::spawn_blocking(move || {
        let to = CopyRoot::open(&destination)?;
        let from = CopyRoot::open(&source)?;
        let mode_supported = crate::git::worktree::creation::fork::root_creation_mode(&source)
            .is_some_and(|mode| mode & 0o111 != 0);
        for (path, object) in paths {
            let name = files::relative(&path)?;
            let content = match files::open(&source, name)? {
                Some((file, facts)) => {
                    let mode = sidekicks_platforms::file_mode_of(&file)?;
                    let digest = files::digest(file, facts)?;
                    if object.as_ref().and_then(|(id, _)| blobs.digests.get(id)) != Some(&digest) {
                        files::keep(&from, &source.join(name), &to, &destination, &digest)?;
                    }
                    let mut permissions = mode & 0o777;
                    if !mode_supported && object.is_some_and(|(_, executable)| executable) {
                        permissions |= 0o111;
                    }
                    if permissions & 0o400 == 0 {
                        return Err(TransferError::Unsupported);
                    }
                    Content::File {
                        digest,
                        permissions,
                    }
                }
                None if object.is_some() => Content::Deleted,
                None => return Err(TransferError::Changed),
            };
            inventory.files.push(WorkingFile { path, content });
        }
        if let Some(store) = lfs {
            for digest in blobs.lfs {
                if files::open(&destination, Path::new(digest.as_str()))?.is_some() {
                    inventory.lfs.push(digest);
                    continue;
                }
                let retained = CopyRoot::open(&store)?;
                let path = crate::git::worktree::kept_copy::saved_state::lfs_object_path(
                    &store,
                    digest.as_str(),
                );
                files::keep(&retained, &path, &to, &destination, &digest)?;
                inventory.lfs.push(digest);
            }
        }
        from.folder(&source)?;
        Ok::<_, TransferError>(inventory)
    })
    .await??;
    if scan(git, root, is_git).await?.preview.revision != selection.revision {
        return Err(TransferError::Changed);
    }
    files::write(payload, INVENTORY, serde_json::to_vec(&inventory)?).await
}
