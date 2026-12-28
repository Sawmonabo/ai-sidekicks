//! Native Git history and staged blobs. A destination base is an exclusion only if
//! the sender has that actual commit. Neither end fetches history or runs a checkout filter.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_std::file::clone_or_copy::{CopyPolicy, CopyRoot};

use super::{PACK, TransferError, files};
use crate::git::cat_file::object_lines;
use crate::git::index_objects::{
    flagged_entries, flagged_entry, frozen_object_read, read_stage_entry, scratch_index_call,
};
use crate::git::process::{GitCall, GitRunner, read_git_common_folder};
use crate::git::turn_snapshot::capture::split_nul_terminated_listing_bytes;
use crate::git::turn_snapshot::command_capture::before_images::{BeforeImage, BeforeImages};
use crate::git::worktree::kept_copy::saved_state::pointed_lfs_object;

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

pub(super) fn parse_index(listing: &[u8]) -> Result<Index, TransferError> {
    let mut paths = Index::new();
    if !listing.is_empty() && !listing.ends_with(&[0]) {
        return Err(TransferError::Invalid);
    }
    for row in split_nul_terminated_listing_bytes(listing) {
        let row = flagged_entry(row).ok_or(TransferError::Invalid)?;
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
        if paths
            .insert(path, Some((entry.object, entry.mode == "100755")))
            .is_some()
        {
            return Err(TransferError::Invalid);
        }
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
    for row in split_nul_terminated_listing_bytes(listing) {
        let row = flagged_entry(row).ok_or(TransferError::Invalid)?;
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

pub(super) async fn pack(
    git: &GitRunner,
    root: &Path,
    payload: &Path,
    head: &GitObjectId,
    destination: Option<&GitObjectId>,
    staged: BTreeSet<GitObjectId>,
) -> Result<Option<GitObjectId>, TransferError> {
    let mut input = object_lines(std::iter::once(head).chain(&staged));
    if let Some(base) = destination {
        if base.as_str().len() != head.as_str().len() {
            return Err(TransferError::Conflict);
        }
        let exists = command(root, &["cat-file", "--batch-check=%(objecttype)"])
            .with_input(object_lines([base]));
        let result = git.run(None, exists).await?;
        if result.stdout == b"commit\n" {
            input.extend_from_slice(format!("^{}\n", base.as_str()).as_bytes());
        }
    }
    let mut args = frozen_object_read(
        root,
        &[
            "-c",
            "pack.writeReverseIndex=false",
            "-c",
            "pack.packSizeLimit=0",
            "pack-objects",
            "--revs",
            "--non-empty",
            "-q",
        ],
    );
    let scratch = tempfile::tempdir_in(payload)?;
    args.push(scratch.path().join("pack").into_os_string());
    let result = git
        .run(
            None,
            GitCall::read(args)
                .with_environment("GIT_ALLOW_PROTOCOL", "")
                .with_input(input),
        )
        .await?;
    if result.stdout.is_empty() {
        return Ok(None);
    }
    let id = GitObjectId::new(
        String::from_utf8(result.stdout)
            .map_err(io::Error::other)?
            .trim()
            .to_owned(),
    )
    .ok_or(TransferError::Invalid)?;
    let pack = scratch.path().join(format!("pack-{}.pack", id.as_str()));
    tokio::fs::rename(pack, payload.join(PACK)).await?;
    scratch.close()?;
    Ok(Some(id))
}

pub(super) async fn import(
    git: &GitRunner,
    target: &Path,
    payload: &Path,
    expected: &GitObjectId,
) -> Result<(), TransferError> {
    let common = read_git_common_folder(git, None, target, None).await?;
    let scratch = tempfile::tempdir_in(payload)?;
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
    let id = expected.clone();
    let payload = payload.to_owned();
    tokio::task::spawn_blocking(move || {
        let to = CopyRoot::open(&common)?;
        let folder = common.join("objects/pack");
        to.folder(&folder)?;
        for (source, extension) in [(payload.join(PACK), "pack"), (index, "idx")] {
            let name = format!("pack-{}.{extension}", id.as_str());
            let destination = folder.join(name);
            let from = CopyRoot::parent_of(&source)?;
            if to.source_if_present(&destination)?.is_none() {
                from.source(&source)?.clone_or_copy(
                    &to,
                    &destination,
                    CopyPolicy::Create,
                    || Ok(()),
                )?;
            }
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
