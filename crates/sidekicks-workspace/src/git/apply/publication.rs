//! Compare checked-out bytes rather than assuming a blob is a worktree file.
//! Publish through the same checked replacements and removals as Undo.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Instant;

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{
    FileFacts, HeldFolder, PathRules, RegularFileChange, RegularFileOpen, ReplacementMode,
    file_facts_of, file_mode_of, open_regular_file, replace_regular_file_while,
};
use sidekicks_std::file::{
    bounded_read::FileSnapshot, checked_file_digest, hashing_copy::copy_with_sha256,
};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use super::index::{Index, LiveIndex};
use super::{PatchChange, PatchError, PatchFile};
use crate::git::turn_snapshot::capture::LARGE_FILE_BYTES;
use crate::git::turn_snapshot::command_capture::TreeEntry;
use crate::git::turn_snapshot::folder_work::OwnerFolderWork;
use crate::git::turn_snapshot::source::CheckoutSource;
use crate::trust_envelope::checkout_path;

#[derive(PartialEq, Eq)]
pub(super) struct Original {
    image: PatchFile,
    facts: FileFacts,
}

type Originals = BTreeMap<FilesystemPath, Option<Original>>;

pub(super) struct Publication {
    pub(super) source: CheckoutSource,
    pub(super) folder: TempDir,
    pub(super) index: LiveIndex,
    pub(super) originals: Originals,
    pub(super) sources: BTreeMap<FilesystemPath, FilesystemPath>,
}

// An uncertain read is never interpreted as a missing file.
fn read(root: &Path, path: &Path) -> io::Result<Option<Original>> {
    let file = match open_regular_file(root, path)? {
        RegularFileOpen::Gone => return Ok(None),
        RegularFileOpen::Opened(file) => file,
        RegularFileOpen::SpecialFile | RegularFileOpen::Link => {
            return Err(io::ErrorKind::InvalidData.into());
        }
    };
    let facts = file_facts_of(&file)?;
    let mode = file_mode_of(&file)?;
    if facts.link_count != 1 || facts.size > LARGE_FILE_BYTES || mode & !0o777 != 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let digest = checked_file_digest(&file, facts, mode)?.ok_or(io::ErrorKind::InvalidData)?;
    Ok(Some(Original {
        facts,
        image: PatchFile { digest, mode },
    }))
}

// Test both ends of a rename or copy. --3way checks the old name, and
// can overwrite a dirty destination without consulting its bytes.
pub(super) async fn originals(
    source: CheckoutSource,
    tree: PathBuf,
    names: BTreeSet<FilesystemPath>,
    index: Index,
) -> io::Result<Originals> {
    tokio::task::spawn_blocking(move || {
        source.require_original()?;
        let mut guards = BTreeMap::new();
        for name in names {
            let path = Path::new(name.as_str());
            if index.conflicts.contains(&name) {
                continue;
            }
            match (index.merged.get(&name), read(&source.checkout_root, path)) {
                (None, Ok(None)) => {
                    guards.insert(name, None);
                }
                (Some(entry), Ok(Some(live))) if entry.is_regular_file() => {
                    if let Ok(Some(baseline)) = read(&tree, path)
                        && live.image.digest == baseline.image.digest
                        && (live.image.mode ^ baseline.image.mode) & 0o100 == 0
                    {
                        guards.insert(name, Some(live));
                    }
                }
                _ => {}
            }
        }
        source.require_original()?;
        Ok(guards)
    })
    .await?
}

impl Publication {
    pub(super) fn plan(
        self,
        targets: &BTreeSet<FilesystemPath>,
        mut skipped: BTreeSet<FilesystemPath>,
        index: &Index,
    ) -> Result<(Self, Vec<PatchChange>, BTreeSet<FilesystemPath>), PatchError> {
        let mut changes = Vec::new();
        for name in targets
            .iter()
            .chain(targets.iter().filter_map(|target| self.sources.get(target)))
            .collect::<BTreeSet<_>>()
        {
            let relative = Path::new(name.as_str());
            let before = self.originals[name].as_ref().map(|file| file.image.clone());
            let conflict = index.conflicts.contains(name);
            let after = match (
                index.merged.get(name),
                read(&self.folder.path().join("tree"), relative),
            ) {
                (None, Ok(None)) if !conflict && before.is_some() => None,
                (entry, Ok(Some(file)))
                    if conflict || entry.is_some_and(TreeEntry::is_regular_file) =>
                {
                    // Copy sources were only read. Never schedule a replacement there.
                    if !targets.contains(name) {
                        continue;
                    }
                    let mut image = file.image;
                    let mode = if let Some(original) = &before {
                        adjusted_mode(original.mode, image.mode)
                    } else if let Some(mode) = self.creation_mode(relative, image.mode)? {
                        mode
                    } else {
                        skipped.insert(name.clone());
                        continue;
                    };
                    // A rename or copy cannot make the source's private bytes
                    // readable to a wider audience at its new name.
                    image.mode = if let Some(from) = self.sources.get(name) {
                        let original = self.originals[from].as_ref().ok_or(PatchError::Path)?;
                        mode & adjusted_mode(original.image.mode, image.mode)
                    } else {
                        mode
                    };
                    Some(image)
                }
                _ => {
                    skipped.insert(name.clone());
                    continue;
                }
            };
            if before == after {
                if conflict {
                    skipped.insert(name.clone());
                }
                continue;
            }
            let path = checkout_path(None, &self.source.checkout_root, relative)
                .and_then(|p| p.into_os_string().into_string().ok())
                .ok_or(PatchError::Path)?;
            changes.push(PatchChange {
                path: FilesystemPath::new(path)?,
                name: name.clone(),
                before,
                after,
                conflict,
            });
        }
        let changes = ordered(changes, &self.sources, &mut skipped);
        Ok((self, changes, skipped))
    }

    // An ancestor without an inheritable ACL also determines the default mode
    // when publication must first make missing directories.
    fn creation_mode(&self, path: &Path, mode: u32) -> io::Result<Option<u32>> {
        let requested = if mode & 0o100 != 0 {
            0o777
        } else {
            PathRules::WRITABLE_FILE_MODE
        };
        HeldFolder::creation_mode_beneath(&self.source.checkout_root, path, requested)
    }

    // Only the host owns checkpoint storage. Send one bounded original at a
    // time. The host checks the kept hash against this plan before claiming it.
    pub(super) async fn send_originals(
        &self,
        changes: &[PatchChange],
        work: &OwnerFolderWork,
        stream: &mut WslStream,
    ) -> io::Result<()> {
        for change in changes {
            let source = self.source.clone();
            let relative = PathBuf::from(change.name.as_str());
            let original = self.originals[&change.name]
                .as_ref()
                .map(|file| (file.facts, file.image.mode));
            let (parent, bytes) = work
                .run_blocking(move || {
                    source.require_original()?;
                    let root = &source.checkout_root;
                    let parent = relative.parent().ok_or(io::ErrorKind::InvalidInput)?;
                    let bytes = if let Some((facts, mode)) = original {
                        let held = HeldFolder::open_beneath(root, parent)?
                            .ok_or(io::ErrorKind::NotFound)?;
                        let snapshot = FileSnapshot::read_isolated(
                            &held,
                            &root.join(&relative),
                            usize::try_from(LARGE_FILE_BYTES).map_err(io::Error::other)?,
                        )?
                        .ok_or(io::ErrorKind::NotFound)?;
                        if file_facts_of(snapshot.file())? != facts
                            || file_mode_of(snapshot.file())? != mode
                        {
                            return Err(io::ErrorKind::InvalidData.into());
                        }
                        Some(snapshot.bytes)
                    } else {
                        if !matches!(open_regular_file(root, &relative)?, RegularFileOpen::Gone) {
                            return Err(io::ErrorKind::InvalidData.into());
                        }
                        None
                    };
                    source.require_original()?;
                    let path = root.join(&relative);
                    Ok::<_, io::Error>((
                        path.parent().ok_or(io::ErrorKind::InvalidInput)?.to_owned(),
                        bytes,
                    ))
                })
                .await??;
            tokio::time::timeout(wsl::CALL_DEADLINE, stream.reply(&parent)).await??;
            if let Some(bytes) = bytes {
                stream.reply_bytes(&bytes).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn publish(
        self,
        changes: Vec<PatchChange>,
        work: &OwnerFolderWork,
        guest: Option<&mut WslStream>,
    ) -> io::Result<BTreeSet<FilesystemPath>> {
        let cancelled = CancellationToken::new();
        let _on_drop = cancelled.clone().drop_guard();
        let owner = work.clone();
        // Recovery takes this same index lock. The host must still be
        // connected after the guest takes it, before the first write.
        let (locked, ready) = tokio::sync::oneshot::channel();
        let (allow, permission) = mpsc::sync_channel(1);
        let remote = guest.is_some();
        let consent = async move {
            if let Some(stream) = guest {
                ready.await.map_err(io::Error::other)?;
                tokio::time::timeout(wsl::CALL_DEADLINE, async {
                    stream.reply(&()).await?;
                    stream.read_reply::<()>().await
                })
                .await??;
                allow.send(()).map_err(io::Error::other)?;
            }
            Ok::<_, io::Error>(())
        };
        let publish = work.run_under_index_lock(move || {
            let _active = remote.then(wsl::hold_guest_request);
            self.source.require_original()?;
            if owner.is_cut() || cancelled.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let lock = self.index.lock();
            let deadline = if remote {
                let deadline = Instant::now() + wsl::CALL_DEADLINE;
                locked.send(()).map_err(|()| io::ErrorKind::Interrupted)?;
                permission
                    .recv_timeout(wsl::CALL_DEADLINE)
                    .map_err(io::Error::other)?;
                Some(deadline)
            } else {
                None
            };
            let lock = match lock {
                Ok(lock) => lock,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "could not confirm the staged files before publishing a cloud patch"
                    );
                    return Ok(changes.into_iter().map(|change| change.name).collect());
                }
            };
            let allowed = || {
                !cancelled.is_cancelled()
                    && !owner.is_cut()
                    && deadline.is_none_or(|limit| Instant::now() < limit)
            };
            let mut outgoing = BTreeMap::<_, Vec<_>>::new();
            for (target, from) in &self.sources {
                outgoing.entry(from).or_default().push(target);
            }
            let mut missed = BTreeSet::new();
            let mut published = BTreeMap::new();
            for change in changes {
                let targets = outgoing.get(&change.name).map_or_default(Vec::as_slice);
                if !allowed()
                    || targets.iter().any(|target| missed.contains(*target))
                    || !self.write(&change, &published, targets, || {
                        lock.require_owned()?;
                        Ok(allowed())
                    })?
                {
                    missed.insert(change.name);
                } else {
                    published.insert(change.name, change.after);
                }
            }
            lock.release()?;
            Ok::<_, io::Error>(missed)
        });
        let ((), missed) = tokio::try_join!(consent, async { publish.await? })?;
        Ok(missed)
    }

    fn write(
        &self,
        change: &PatchChange,
        published: &BTreeMap<FilesystemPath, Option<PatchFile>>,
        targets: &[&FilesystemPath],
        permit: impl Fn() -> io::Result<bool>,
    ) -> io::Result<bool> {
        let root = &self.source.checkout_root;
        let relative = Path::new(change.name.as_str());
        let original = &self.originals[&change.name];
        let check = || {
            self.source.require_original()?;
            let matches = |name: &FilesystemPath| -> io::Result<bool> {
                let seen = read(root, Path::new(name.as_str()))?;
                if let Some(expected) = published.get(name) {
                    Ok(&seen.map(|file| file.image) == expected)
                } else {
                    Ok(self.originals.get(name) == Some(&seen))
                }
            };
            if let Some(from) = self.sources.get(&change.name)
                && !matches(from)?
            {
                return Ok(RegularFileChange::Skip);
            }
            for target in targets {
                if !matches(target)? {
                    return Ok(RegularFileChange::Skip);
                }
            }
            if original.is_none()
                && let Some(after) = &change.after
                && self
                    .creation_mode(relative, after.mode)?
                    .is_none_or(|mask| after.mode & !mask != 0)
            {
                return Ok(RegularFileChange::Skip);
            }
            if !matches(&change.name)? {
                return Ok(RegularFileChange::Skip);
            }
            self.source.require_original()?;
            if !permit()? {
                return Ok(RegularFileChange::Skip);
            }
            Ok(if original.is_some() {
                RegularFileChange::Replace
            } else {
                RegularFileChange::Create
            })
        };
        if check()? == RegularFileChange::Skip {
            return Ok(false);
        }
        if let Some(after) = &change.after {
            let RegularFileOpen::Opened(file) =
                open_regular_file(&self.folder.path().join("tree"), relative)?
            else {
                return Err(io::ErrorKind::InvalidData.into());
            };
            replace_regular_file_while(
                root,
                relative,
                ReplacementMode::Exact(after.mode),
                |out| {
                    let digest =
                        copy_with_sha256(&mut file.take(LARGE_FILE_BYTES + 1), out, |_| {})?;
                    if base16ct::lower::encode_string(&digest) != after.digest {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    Ok(())
                },
                check,
            )
        } else {
            let parent = relative.parent().ok_or(io::ErrorKind::InvalidInput)?;
            let name = Path::new(relative.file_name().ok_or(io::ErrorKind::InvalidInput)?);
            let Some(held) = HeldFolder::open_beneath(root, parent)? else {
                return Ok(false);
            };
            let Some((file, facts)) = held.open_isolated_file(&root.join(parent), name)? else {
                return Ok(false);
            };
            if original.as_ref().is_none_or(|input| input.facts != facts) {
                return Ok(false);
            }
            held.remove_regular_file_while(&root.join(parent), name, &file, || {
                Ok(check()? == RegularFileChange::Replace)
            })
        }
    }
}

// Git changes the executable bit. Leave other permissions where they were.
fn adjusted_mode(original: u32, requested: u32) -> u32 {
    if (original ^ requested) & 0o100 == 0 {
        original
    } else {
        (original & !0o111) | (requested & 0o111 & (original >> 2))
    }
}

// Publish the end of each rename chain first. A failed destination
// protects its source, including a source that would itself be replaced.
// A cycle has no safe first replacement and stays out of the checkpoint.
fn ordered(
    changes: Vec<PatchChange>,
    sources: &BTreeMap<FilesystemPath, FilesystemPath>,
    skipped: &mut BTreeSet<FilesystemPath>,
) -> Vec<PatchChange> {
    let mut pending = changes
        .into_iter()
        .map(|change| (change.name.clone(), change))
        .collect::<BTreeMap<_, _>>();
    let mut linked = BTreeMap::<_, Vec<_>>::new();
    for (target, from) in sources {
        linked.entry(target).or_default().push(from);
        linked.entry(from).or_default().push(target);
    }
    let mut remaining = skipped.iter().cloned().collect::<Vec<_>>();
    while let Some(name) = remaining.pop() {
        pending.remove(&name);
        if let Some(neighbors) = linked.remove(&name) {
            for neighbor in neighbors {
                if (pending.contains_key(neighbor) || sources.contains_key(neighbor))
                    && skipped.insert(neighbor.clone())
                {
                    remaining.push(neighbor.clone());
                }
            }
        }
    }
    let mut waiting = BTreeMap::<_, usize>::new();
    for target in pending.keys() {
        if let Some(from) = sources.get(target) {
            *waiting.entry(from).or_default() += 1;
        }
    }
    let mut ready = pending
        .keys()
        .filter(|name| !waiting.contains_key(*name))
        .cloned()
        .collect::<BTreeSet<_>>();
    let mut ordered = Vec::with_capacity(pending.len());
    while let Some(name) = ready.pop_first() {
        if let Some(from) = sources.get(&name)
            && let Some(count) = waiting.get_mut(from)
        {
            *count -= 1;
            if *count == 0 && pending.contains_key(from) {
                ready.insert(from.clone());
            }
        }
        if let Some(change) = pending.remove(&name) {
            ordered.push(change);
        }
    }
    skipped.extend(pending.into_keys());
    ordered
}
