//! Native Git history and staged blobs. A destination base is an exclusion only if
//! the sender has that actual commit. Neither end fetches history or runs a checkout filter.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read as _, Write as _};
use std::path::Path;

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_std::file::clone_or_copy::{CopyPolicy, CopyRoot};
use tokio_util::io::SyncIoBridge;
use tokio_util::sync::CancellationToken;

use super::{PACK, TransferError, WorkspacePayload, files};
use crate::git::cat_file::object_lines;
use crate::git::index_objects::{
    FlaggedEntry, flagged_entries, flagged_entry, frozen_object_read, read_stage_entry,
    scratch_index_call,
};
use crate::git::process::{GitCall, GitRead, GitRunner, read_git_common_folder};
use crate::git::turn_snapshot::command_capture::before_images::{BeforeImage, BeforeImages};
use crate::git::worktree::kept_copy::saved_state::{
    LFS_POINTER_MAX_BYTES, lfs_objects, pointed_lfs_object,
};

pub(super) type Index = BTreeMap<FilesystemPath, Option<(GitObjectId, bool)>>;

#[derive(Default)]
pub(super) struct Blobs {
    pub(super) digests: BTreeMap<GitObjectId, Sha256Hex>,
    pub(super) lfs: BTreeSet<Sha256Hex>,
}

pub(super) fn command(root: &Path, args: &[&str]) -> GitCall {
    GitCall::read(frozen_object_read(root, args))
        .with_environment("GIT_ALLOW_PROTOCOL", "")
        .with_environment("GIT_NO_LAZY_FETCH", "1")
}

pub(super) async fn index(git: &GitRunner, root: &Path) -> Result<Vec<u8>, TransferError> {
    let answer = git.run(None, flagged_entries(root)).await?;
    if !answer.stderr.is_empty() {
        return Err(TransferError::Invalid);
    }
    Ok(answer.stdout)
}

// An empty index has no rows. Every other listing must survive rebuilding byte for byte,
// including each terminator. A merged stage cannot carry the unmerged flag.
fn index_rows(listing: &[u8]) -> impl Iterator<Item = Result<FlaggedEntry<'_>, TransferError>> {
    listing.split_inclusive(|&byte| byte == 0).map(|record| {
        let field = record.strip_suffix(&[0]).ok_or(TransferError::Invalid)?;
        if matches!(field.first(), Some(b'M' | b'm')) {
            return Err(TransferError::Unsupported);
        }
        flagged_entry(field).ok_or(TransferError::Invalid)
    })
}

pub(super) fn parse_index(listing: &[u8]) -> Result<Index, TransferError> {
    let mut paths = Index::new();
    for row in index_rows(listing) {
        let row = row?;
        let entry = read_stage_entry(row.entry).ok_or(TransferError::Invalid)?;
        if entry.stage != 0 || !matches!(entry.mode, "100644" | "100755") {
            return Err(TransferError::Unsupported);
        }
        let path = FilesystemPath::new(
            std::str::from_utf8(entry.path)
                .map_err(io::Error::other)?
                .to_owned(),
        )
        .map_err(io::Error::other)?;
        files::relative(&path)?;
        // Git emits merged entries in strict byte order and sorts them again on write.
        if paths
            .last_key_value()
            .is_some_and(|(last, _)| last >= &path)
        {
            return Err(TransferError::Invalid);
        }
        paths.insert(path, Some((entry.object, entry.mode == "100755")));
    }
    Ok(paths)
}

// Rebuild only a private index. Feed Git the validated stage records, then put back
// the flags that keep sparse absences and assume-unchanged entries out of status.
pub(super) async fn write_index(
    git: &GitRunner,
    root: &Path,
    index: &Path,
    listing: &[u8],
) -> Result<(), TransferError> {
    let mut entries = Vec::with_capacity(listing.len());
    let mut skipped = Vec::new();
    let mut assumed = Vec::new();
    for row in index_rows(listing) {
        let row = row?;
        entries.extend_from_slice(row.entry);
        entries.push(0);
        if row.skipped || row.assumed {
            let entry = read_stage_entry(row.entry).ok_or(TransferError::Invalid)?;
            if row.skipped {
                skipped.extend_from_slice(entry.path);
                skipped.push(0);
            }
            if row.assumed {
                assumed.extend_from_slice(entry.path);
                assumed.push(0);
            }
        }
    }
    let call =
        |args: &[&str]| scratch_index_call(root, args).with_environment("GIT_INDEX_FILE", index);
    let create = if entries.is_empty() {
        call(&["read-tree", "--empty"])
    } else {
        call(&["update-index", "-z", "--index-info"]).with_input(entries)
    };
    git.run(None, create).await?;
    for (flag, names) in [
        ("--skip-worktree", skipped),
        ("--assume-unchanged", assumed),
    ] {
        if !names.is_empty() {
            git.run(
                None,
                call(&["update-index", flag, "-z", "--stdin"]).with_input(names),
            )
            .await?;
        }
    }
    let rebuilt = git
        .run(None, call(&["ls-files", "--stage", "-v", "-z"]))
        .await?;
    if !rebuilt.stderr.is_empty() || rebuilt.stdout != listing {
        return Err(TransferError::Invalid);
    }
    Ok(())
}

pub(super) async fn blobs(
    git: &GitRunner,
    root: &Path,
    index: &Index,
) -> Result<Blobs, TransferError> {
    let ids = index
        .values()
        .flatten()
        .map(|(id, _)| id.clone())
        .collect::<BTreeSet<_>>();
    let mut images = BeforeImages::in_checkout(git, None, root, ids.into_iter().collect())
        .await
        .map_err(io::Error::other)?;
    let mut blobs = Blobs::default();
    while let Some(batch) = images.next_batch().await.map_err(io::Error::other)? {
        blobs = tokio::task::spawn_blocking(move || {
            for (id, image) in batch {
                match image {
                    BeforeImage::Read(bytes) => {
                        if let Some(oid) = pointed_lfs_object(&bytes) {
                            blobs
                                .lfs
                                .insert(Sha256Hex::new(oid).ok_or(TransferError::Invalid)?);
                        }
                        blobs.digests.insert(id, files::hex(&Sha256::digest(bytes)));
                    }
                    // The working version travels as a separately streamed file.
                    BeforeImage::OverBound { .. } => {}
                    BeforeImage::Missing => return Err(TransferError::Invalid),
                }
            }
            Ok::<_, TransferError>(blobs)
        })
        .await??;
    }
    Ok(blobs)
}

// Include pointers introduced anywhere in the transferred history, even if later
// commits or a staged deletion removed them from the current index.
pub(super) async fn history_lfs(
    git: &GitRunner,
    root: &Path,
    head: &GitObjectId,
    excluded: Option<&GitObjectId>,
    cancel: &CancellationToken,
) -> Result<BTreeSet<Sha256Hex>, TransferError> {
    let mut result = BTreeSet::new();
    if excluded == Some(head) {
        return Ok(result);
    }
    let mut revisions = object_lines([head]);
    if let Some(base) = excluded {
        revisions.extend_from_slice(format!("^{}\n", base.as_str()).as_bytes());
    }
    let listing = git
        .run(
            None,
            command(
                root,
                &[
                    "rev-list",
                    "--objects",
                    "--no-object-names",
                    &format!("--filter=blob:limit={}", LFS_POINTER_MAX_BYTES + 1),
                    "--stdin",
                ],
            )
            .with_input(revisions),
        )
        .await?;
    let text = std::str::from_utf8(&listing.stdout).map_err(io::Error::other)?;
    let mut lines = text.lines().peekable();
    while lines.peek().is_some() {
        super::payload::canceled(cancel)?;
        let ids = lines
            .by_ref()
            .take(8192)
            .map(|id| GitObjectId::new(id.to_owned()).ok_or(TransferError::Invalid))
            .collect::<Result<Vec<_>, _>>()?;
        for digest in lfs_objects(git, None, root, &ids)
            .await
            .map_err(io::Error::other)?
        {
            result.insert(Sha256Hex::new(digest).ok_or(TransferError::Invalid)?);
        }
    }
    Ok(result)
}

pub(super) async fn pack(
    git: &GitRunner,
    root: &Path,
    owner: &WorkspacePayload,
    head: &GitObjectId,
    destination: Option<&GitObjectId>,
    staged: BTreeSet<GitObjectId>,
) -> Result<(Option<GitObjectId>, Option<GitObjectId>), TransferError> {
    let mut excluded = None;
    let mut input = object_lines(std::iter::once(head).chain(&staged));
    if let Some(base) = destination {
        if base.as_str().len() != head.as_str().len() {
            return Err(TransferError::Conflict);
        }
        let exists = command(root, &["cat-file", "--batch-check=%(objecttype)"])
            .with_input(object_lines([base]));
        let result = git.run(None, exists).await?;
        if result.stdout == b"commit\n" {
            excluded = Some(base.clone());
            input.extend_from_slice(format!("^{}\n", base.as_str()).as_bytes());
        }
    }
    // Admit each chunk before writing it. The receiver runs strict index-pack and
    // checks its answer against the trailer for this repository's object format.
    let call = command(
        root,
        &["pack-objects", "--stdout", "--revs", "--non-empty", "-q"],
    )
    .with_input(input);
    owner.check()?;
    let (reader, sink) = tokio::io::duplex(ARTIFACT_CHUNK_MAX_BYTES);
    let source = owner.clone();
    let width = head.as_str().len() / 2;
    let capture = tokio::task::spawn_blocking(move || {
        let mut input = SyncIoBridge::new(reader);
        let mut output = None;
        let mut buffer = vec![0u8; ARTIFACT_CHUNK_MAX_BYTES];
        let mut trailer = Vec::with_capacity(width);
        loop {
            source.check()?;
            let count = input.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            let bytes = &buffer[..count];
            let overhead = if output.is_none() { 4096 } else { 0 };
            let _pending = source.reserve(count as u64 + overhead)?;
            let file = match &mut output {
                Some(file) => file,
                None => output.insert(sidekicks_platforms::create_new_file(
                    &source.path().join(PACK),
                    0o600,
                )?),
            };
            file.write_all(bytes)?;
            let retain = width.saturating_sub(count).min(trailer.len());
            trailer.drain(..trailer.len() - retain);
            trailer.extend_from_slice(&bytes[count.saturating_sub(width)..]);
        }
        let Some(file) = output else {
            return Ok::<_, TransferError>(None);
        };
        file.sync_all()?;
        source.check()?;
        sidekicks_platforms::HeldFolder::open(source.path())?.flush(source.path())?;
        let id = GitObjectId::new(base16ct::lower::encode_string(&trailer))
            .filter(|id| id.as_str().len() == width * 2)
            .ok_or(TransferError::Invalid)?;
        Ok(Some(id))
    });
    let git_read = async {
        let (_, sink) = git
            .run_checked_read(
                call,
                (),
                async { Ok(()) },
                drop,
                sink,
                GitRead::Write(|sink| sink),
            )
            .await?;
        drop(sink);
        Ok::<_, TransferError>(())
    };
    let (result, captured) = tokio::join!(git_read, capture);
    let id = captured??;
    result?;
    Ok((id, excluded))
}

pub(super) async fn import(
    git: &GitRunner,
    target: &Path,
    owner: &WorkspacePayload,
    expected: &GitObjectId,
) -> Result<(), TransferError> {
    let common = read_git_common_folder(git, None, target, None).await?;
    owner.check()?;
    let payload = owner.path();
    let scratch = tempfile::tempdir_in(payload.parent().ok_or(TransferError::Invalid)?)?;
    let index = scratch.path().join("history.idx");
    let (_, facts) = files::open(payload, Path::new(PACK))?.ok_or(TransferError::Invalid)?;
    let mut args = frozen_object_read(target, &["index-pack", "--strict", "--no-rev-index", "-o"]);
    args.push(index.clone().into_os_string());
    args.push(payload.join(PACK).into_os_string());
    let result = git
        .run(
            None,
            GitCall::read(args).with_environment("GIT_ALLOW_PROTOCOL", ""),
        )
        .await?;
    if result.stdout.trim_ascii() != expected.as_str().as_bytes()
        || files::open(payload, Path::new(PACK))?.is_none_or(|(_, current)| current != facts)
    {
        return Err(TransferError::Invalid);
    }
    owner.check()?;
    let owner = owner.clone();
    let id = expected.clone();
    let payload = payload.to_owned();
    tokio::task::spawn_blocking(move || {
        owner.check()?;
        let to = CopyRoot::open(&common)?;
        let folder = common.join("objects/pack");
        let held = to.folder(&folder)?;
        for (source, extension) in [(payload.join(PACK), "pack"), (index, "idx")] {
            let name = format!("pack-{}.{extension}", id.as_str());
            let destination = folder.join(name);
            let from = CopyRoot::parent_of(&source)?;
            if to.source_if_present(&destination)?.is_none() {
                from.source(&source)?.clone_or_copy(
                    &to,
                    &destination,
                    CopyPolicy::Create,
                    || {
                        owner.check()?;
                        held.require_named_entry(&folder)
                    },
                )?;
            }
            // clone_or_copy flushes the bytes before publishing the entry.
            // Repeat the parent flush even when a retry finds the file.
            held.flush(&folder)?;
        }
        scratch.close()
    })
    .await??;
    let mut verify = frozen_object_read(target, &["index-pack", "--verify", "--no-rev-index"]);
    let common = read_git_common_folder(git, None, target, None).await?;
    verify.push(
        common
            .join(format!("objects/pack/pack-{}.pack", expected.as_str()))
            .into_os_string(),
    );
    git.run(None, GitCall::read(verify)).await?;
    Ok(())
}
