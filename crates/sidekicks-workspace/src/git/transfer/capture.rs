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
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::transfer::{
    WorkspaceTransferFile, WorkspaceTransferPreview, WorkspaceTransferSelection,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::{HeldFolder, PathRules, entry_identity};
use sidekicks_std::file::clone_or_copy::CopyRoot;
use tokio_util::sync::CancellationToken;

use super::{
    Content, INDEX, INVENTORY, Inventory, TransferError, WorkingFile, WorkspacePayload,
    destination_head, files, objects, payload::canceled,
};
use crate::git::GIT_ENTRY_NAME;
use crate::git::process::{GitError, GitRunner};
use crate::git::worktree::risks::{hidden_changes, read_unpushed_commit_count};
use crate::git::worktree::uncommitted::{Change, IgnoredFiles, changes};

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

pub(super) async fn preview(
    git: &GitRunner,
    root: &Path,
    is_git: bool,
) -> Result<WorkspaceTransferPreview, TransferError> {
    let scan = scan(
        git,
        root,
        is_git,
        Purpose::Preview,
        &CancellationToken::new(),
    )
    .await?;
    if !scan.can_capture || json_utf8_byte_length(&scan.preview)? > MAX_MESSAGE_BYTES {
        return Err(TransferError::Unsupported);
    }
    Ok(scan.preview)
}

enum Purpose<'a> {
    Preview,
    Capture(Option<&'a WorkspaceTransferSelection>),
}

async fn scan(
    git: &GitRunner,
    root: &Path,
    is_git: bool,
    purpose: Purpose<'_>,
    cancel: &CancellationToken,
) -> Result<Scan, TransferError> {
    let previewing = matches!(purpose, Purpose::Preview);
    let selected = match purpose {
        Purpose::Capture(Some(selection)) => {
            Some(selection.files.iter().cloned().collect::<BTreeSet<_>>())
        }
        Purpose::Preview | Purpose::Capture(None) => None,
    };
    let mut can_capture = true;
    let (head, index, local_commits, mut entries) = if is_git {
        let head = destination_head(git, None, root).await?;
        let index = objects::index(git, root).await?;
        let count = if previewing {
            read_unpushed_commit_count(git, None, root, Some(&head))
                .await
                .map_err(io::Error::other)?
        } else {
            SafeInt::ZERO
        };
        let mut names = BTreeMap::new();
        let listing = if previewing {
            IgnoredFiles::Listed
        } else {
            IgnoredFiles::TrackedOnly
        };
        let status = git
            .run(None, objects::command(root, &listing.status()))
            .await?;
        if !status.stderr.is_empty() {
            return Err(TransferError::Invalid);
        }
        changes(&status.stdout, |name, original, row| {
            let key = if matches!(row, Change::Ignored | Change::Untracked) {
                // An optional name outside the wire vocabulary cannot be chosen.
                let Ok(path) = path_of(name) else {
                    return Ok(());
                };
                path
            } else {
                path_of(name)?
            };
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
        })?;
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
        if let Some(wanted) = &selected {
            selected_untracked(git, root, wanted, &mut names, cancel).await?;
        }
        (
            Some(head),
            index,
            count,
            names.into_values().collect::<Vec<_>>(),
        )
    } else {
        let path = root.to_owned();
        let stop = cancel.clone();
        let names =
            tokio::task::spawn_blocking(move || plain(&path, selected.as_ref(), previewing, &stop))
                .await??;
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
    let stop = cancel.clone();
    let preview = tokio::task::spawn_blocking(move || {
        let held = HeldFolder::open(&root)?;
        hash.update(held.identity()?.to_string());
        for entry in &mut entries {
            canceled(&stop)?;
            if entry.untracked {
                let file = match files::relative(&entry.path) {
                    Ok(relative) => entry_identity(&root.join(relative))?.metadata.is_file(),
                    Err(_) if previewing || is_git => false,
                    Err(error) => return Err(error),
                };
                if !file {
                    entry.untracked = false;
                    entry.ignored = true;
                }
            }
            // The offer records the eligible new names separately. Unselected files
            // cannot invalidate the mandatory Git state or reveal their contents.
            if !entry.staged && !entry.unstaged {
                continue;
            }
            for flag in [entry.staged, entry.unstaged, entry.deleted] {
                hash.update([u8::from(flag)]);
            }
            hash.update(entry.path.as_str());
            hash.update([0]);
            // A staged deletion can share its spelling with a replacement.
            // Fingerprint the deletion without opening the ignored or optional file.
            if !entry.deleted && !entry.ignored && !entry.untracked {
                let relative = files::relative(&entry.path)?;
                if let Some((file, facts)) = files::open(&root, relative)? {
                    hash.update(facts.identity.to_string());
                    hash.update(facts.size.to_le_bytes());
                    hash.update(facts.changed.to_le_bytes());
                    hash.update(facts.modified.to_le_bytes());
                    hash.update(files::digest_cancelable(file, facts, &stop)?.as_str());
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
    Ok(Scan {
        preview,
        head,
        index,
        can_capture,
    })
}

// Let Git apply all its ignore rules to the selected literal names. A
// changed selection can only pass if Git still lists every exact name as new.
async fn selected_untracked(
    git: &GitRunner,
    root: &Path,
    selected: &BTreeSet<FilesystemPath>,
    names: &mut BTreeMap<FilesystemPath, WorkspaceTransferFile>,
    cancel: &CancellationToken,
) -> Result<(), TransferError> {
    let mut paths = selected.iter().peekable();
    while paths.peek().is_some() {
        canceled(cancel)?;
        // Bound the argument list even for long quoted names on Windows.
        let mut args = vec![
            "--literal-pathspecs",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
        ];
        let mut bytes = 0;
        while let Some(path) =
            paths.next_if(|path| bytes == 0 || bytes + path.as_str().len() < 8192)
        {
            files::relative(path)?;
            bytes += path.as_str().len() + 3;
            args.push(path.as_str());
        }
        let answer = git.run(None, objects::command(root, &args)).await?;
        if !answer.stderr.is_empty() || !answer.stdout.ends_with(&[0]) {
            return Err(TransferError::Changed);
        }
        for path in
            crate::git::turn_snapshot::capture::split_nul_terminated_listing_bytes(&answer.stdout)
        {
            let path = path_of(path)?;
            if !selected.contains(&path) {
                return Err(TransferError::Changed);
            }
            names
                .entry(path.clone())
                .or_insert_with(|| new_entry(path))
                .untracked = true;
        }
    }
    Ok(())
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

fn plain(
    root: &Path,
    selected: Option<&BTreeSet<FilesystemPath>>,
    previewing: bool,
    cancel: &CancellationToken,
) -> Result<Vec<WorkspaceTransferFile>, TransferError> {
    let mut entries = Vec::new();
    let mut excluded = BTreeSet::new();
    let git_name = std::ffi::OsStr::new(GIT_ENTRY_NAME);
    let included = selected.map(|names| {
        names
            .iter()
            .flat_map(|name| {
                Path::new(name.as_str())
                    .ancestors()
                    .map(|part| root.join(part))
            })
            .collect::<BTreeSet<_>>()
    });
    let walk = WalkBuilder::new(root)
        .hidden(false)
        .parents(false)
        .require_git(false)
        .git_global(false)
        .git_exclude(false)
        .follow_links(false)
        .filter_entry(move |entry| {
            !entry.file_name().eq_ignore_ascii_case(git_name)
                && included
                    .as_ref()
                    .is_none_or(|paths| paths.contains(entry.path()))
        })
        .build();
    let relative = |path: &Path| -> Result<FilesystemPath, TransferError> {
        let name = path.strip_prefix(root).map_err(io::Error::other)?;
        if name.to_str().is_none() {
            return Err(TransferError::Unsupported);
        }
        Ok(FilesystemPath::new(PathRules::NATIVE.posix_form(name)).map_err(io::Error::other)?)
    };
    for entry in walk {
        canceled(cancel)?;
        let entry = entry.map_err(io::Error::other)?;
        if let Some(error) = entry.error() {
            return Err(io::Error::other(error.to_string()).into());
        }
        excluded.remove(entry.path());
        if entry.depth() == 0 || entry.file_type().is_some_and(|kind| kind.is_dir()) {
            if !previewing {
                continue;
            }
            // Only enumerate the entries of a folder the ignore walker admitted. A name that
            // the walker skips remains excluded, without opening it or descending inside.
            for child in std::fs::read_dir(entry.path())? {
                canceled(cancel)?;
                let child = child?;
                if !child.file_name().eq_ignore_ascii_case(git_name) {
                    excluded.insert(child.path());
                }
            }
        } else {
            let name = match relative(entry.path()) {
                Ok(name) => name,
                Err(_) if previewing => continue,
                Err(error) => return Err(error),
            };
            let mut file = new_entry(name);
            file.untracked = true;
            entries.push(file);
        }
    }
    for path in excluded {
        let Ok(name) = relative(&path) else { continue };
        let mut file = new_entry(name);
        file.ignored = true;
        entries.push(file);
    }
    Ok(entries)
}

/// The Git base and checkout-relative execution path for a single capture.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Input {
    pub(super) is_git: bool,
    pub(super) destination: Option<GitObjectId>,
    pub(super) execution: Option<FilesystemPath>,
}

fn selected_paths(
    scan: &Scan,
    selection: Option<&WorkspaceTransferSelection>,
) -> Result<(objects::Index, BTreeSet<GitObjectId>), TransferError> {
    if !scan.can_capture {
        return Err(TransferError::Unsupported);
    }
    let mut selected = BTreeSet::new();
    if let Some(selection) = selection {
        if scan.preview.revision != selection.revision {
            return Err(TransferError::Changed);
        }
        selected.extend(selection.files.iter().cloned());
        if selected.len() != selection.files.len() {
            return Err(TransferError::Invalid);
        }
    }
    let mut staged = BTreeSet::new();
    let mut paths = objects::parse_index(&scan.index)?;
    for entry in &scan.preview.files {
        if entry.ignored {
            continue;
        }
        if entry.staged
            && let Some(Some((object, _))) = paths.get(&entry.path)
        {
            staged.insert(object.clone());
        }
        if entry.untracked && (selection.is_none() || selected.remove(&entry.path)) {
            paths.entry(entry.path.clone()).or_insert(None);
        }
    }
    if !selected.is_empty() {
        return Err(TransferError::Changed);
    }
    Ok((paths, staged))
}

fn working_files(
    source: &Path,
    paths: objects::Index,
    cancel: &CancellationToken,
    mut save: impl FnMut(&Path, &Sha256Hex, Option<&GitObjectId>) -> Result<(), TransferError>,
) -> Result<Vec<WorkingFile>, TransferError> {
    let mode_supported = crate::git::worktree::creation::fork::root_creation_mode(source)
        .is_some_and(|mode| mode & 0o111 != 0);
    let mut entries = Vec::new();
    for (path, object) in paths {
        canceled(cancel)?;
        let name = files::relative(&path)?;
        let content = match files::open(source, name)? {
            Some((file, facts)) => {
                let mut permissions = sidekicks_platforms::file_mode_of(&file)? & 0o777;
                let digest = files::digest_cancelable(file, facts, cancel)?;
                save(name, &digest, object.as_ref().map(|(id, _)| id))?;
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
        entries.push(WorkingFile { path, content });
    }
    Ok(entries)
}

fn selected_digest(
    revision: &Sha256Hex,
    files: &[WorkingFile],
) -> Result<Sha256Hex, TransferError> {
    let mut hash = Sha256::new();
    hash.update(revision.as_str());
    for file in files {
        hash.update(serde_json::to_vec(file)?);
    }
    Ok(files::hex(&hash.finalize()))
}

pub(super) async fn fingerprint(
    git: &GitRunner,
    root: &Path,
    is_git: bool,
    selection: Option<&WorkspaceTransferSelection>,
    cancel: &CancellationToken,
) -> Result<Sha256Hex, TransferError> {
    canceled(cancel)?;
    let scan = scan(git, root, is_git, Purpose::Capture(selection), cancel).await?;
    let (paths, _) = selected_paths(&scan, selection)?;
    let cancel = cancel.clone();
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        let held = HeldFolder::open(&root)?;
        let entries = working_files(&root, paths, &cancel, |_, _, _| Ok(()))?;
        held.require_named_entry(&root)?;
        selected_digest(&scan.preview.revision, &entries)
    })
    .await?
}

pub(super) async fn freeze(
    git: &GitRunner,
    root: &Path,
    input: Input,
    selection: Option<&WorkspaceTransferSelection>,
    payload: &WorkspacePayload,
) -> Result<Sha256Hex, TransferError> {
    let scan = scan(
        git,
        root,
        input.is_git,
        Purpose::Capture(selection),
        &payload.cancel,
    )
    .await?;
    let (paths, staged) = selected_paths(&scan, selection)?;
    let Scan {
        head,
        index,
        preview,
        ..
    } = scan;
    let mut inventory = Inventory {
        head,
        pack: None,
        excluded: None,
        execution: input.execution,
        files: Vec::new(),
        lfs: Vec::new(),
    };
    payload.check()?;
    if let Some(head) = &inventory.head {
        (inventory.pack, inventory.excluded) =
            objects::pack(git, root, payload, head, input.destination.as_ref(), staged).await?;
        payload.check()?;
        files::write(payload, INDEX, index).await?;
    }
    let mut blobs = objects::blobs(git, root, &paths).await?;
    if let Some(head) = &inventory.head {
        blobs.lfs.extend(
            objects::history_lfs(
                git,
                root,
                head,
                inventory.excluded.as_ref(),
                &payload.cancel,
            )
            .await?,
        );
    }
    let source = root.to_owned();
    let owner = payload.clone();
    let destination = payload.path().to_owned();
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
        inventory.files = working_files(&source, paths, &owner.cancel, |name, digest, object| {
            if object.and_then(|id| blobs.digests.get(id)) != Some(digest) {
                owner.check()?;
                files::keep(&from, &source.join(name), &to, &owner, digest)?;
            }
            Ok(())
        })?;
        if let Some(store) = lfs {
            for digest in blobs.lfs {
                owner.check()?;
                if files::open(&destination, Path::new(digest.as_str()))?.is_some() {
                    inventory.lfs.push(digest);
                    continue;
                }
                let retained = CopyRoot::open(&store)?;
                let path = crate::git::worktree::kept_copy::saved_state::lfs_object_path(
                    &store,
                    digest.as_str(),
                );
                files::keep(&retained, &path, &to, &owner, &digest)?;
                inventory.lfs.push(digest);
            }
        }
        from.folder(&source)?;
        Ok::<_, TransferError>(inventory)
    })
    .await??;
    payload.check()?;
    let digest = selected_digest(&preview.revision, &inventory.files)?;
    files::write(payload, INVENTORY, serde_json::to_vec(&inventory)?).await?;
    Ok(digest)
}
