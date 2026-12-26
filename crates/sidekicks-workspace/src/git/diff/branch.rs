//! Branch comparisons pinned to the two resolved commits. Commit authorship comes only from
//! Git's interpretation of the trailers.

use std::path::Path;

use sidekicks_contracts::git::local::DiffCommit;
use sidekicks_contracts::git::shared::{GitShortObjectId, HostingAddress};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::{GitDiffRange, GitObjectId, ReviewFileCommit};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::instant::WireInstant;

use super::{DiffError, FilePatch, one_id, pinned_read, read_patches};
use crate::git::process::{GitCall, GitRunner, background_read};
use crate::git::worktree::reads::{
    read_branch_figures, read_current_branch, read_remote_default_branch,
};

/// A ref and its pinned commit.
pub struct ComparisonEnd {
    /// The branch label.
    pub name: String,
    /// The commit at the time of the read.
    pub commit: GitObjectId,
}

/// The two branches used for a local comparison or returned by the host.
pub struct BranchPair {
    /// The request that supplied these commits, absent on a local branch.
    pub request_url: Option<HostingAddress>,
    /// The base against which the branch's work is compared.
    pub base: ComparisonEnd,
    /// The branch carrying the changes.
    pub head: ComparisonEnd,
}

/// Changes and the full commit picker even when one commit is selected.
pub struct BranchChanges {
    /// The selected commit, or the tip when comparing the entire branch.
    pub post_image: GitObjectId,
    /// The merge base or first parent that the files were compared against.
    pub base_commit_id: GitObjectId,
    /// Newest first, each with its run if named by the commit.
    pub history: Vec<(DiffCommit, Option<RunId>)>,
    /// Changes since the fork point or since the selected commit's parent.
    pub files: Vec<FilePatch>,
}

async fn commit(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    name: &str,
) -> Result<GitObjectId, DiffError> {
    one_id(
        git,
        place,
        root,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{name}^{{commit}}"),
        ],
    )
    .await
}

/// Reads the session's branch and resolves its chosen or recorded base. A repository without a
/// recorded base prefers the remote's default, then main or master, then the newest other branch.
pub async fn local_branches(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    base: Option<String>,
) -> Result<BranchPair, DiffError> {
    let branch = read_current_branch(git, place, root).await?;
    let name = branch.as_deref().unwrap_or("HEAD");
    let preferred = match base {
        Some(base) => Some(base),
        None => read_remote_default_branch(git, place, root).await?,
    };
    let base = if let Some(base) = preferred.filter(|base| base != name) {
        base
    } else {
        let mut branches = read_branch_figures(git, place, root).await?;
        branches.retain(|candidate| candidate.name != name);
        branches.sort_by_key(|candidate| {
            (
                match candidate.name.as_str() {
                    "main" => 0,
                    "master" => 1,
                    _ => 2,
                },
                std::cmp::Reverse(candidate.newest_commit_seconds),
            )
        });
        branches
            .into_iter()
            .next()
            .map_or_else(|| name.to_owned(), |candidate| candidate.name)
    };
    let head = commit(git, place, root, "HEAD").await?;
    let base_id = commit(git, place, root, &base).await?;
    Ok(BranchPair {
        request_url: None,
        base: ComparisonEnd {
            name: base,
            commit: base_id,
        },
        head: ComparisonEnd {
            name: name.to_owned(),
            commit: head,
        },
    })
}

const LOG_FIELDS: &str = "--format=%H%x00%h%x00%ct%x00%(trailers:key=Agent-Run,valueonly)%x00%s";

/// Compares the branch to its merge base or one of its commits to that commit's first parent.
pub async fn read_branch(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    pair: &BranchPair,
    selected: Option<&GitObjectId>,
    saved: Option<&GitDiffRange>,
) -> Result<BranchChanges, DiffError> {
    if saved.is_some_and(|range| selected.is_some() || range.request_url != pair.request_url) {
        return Err(DiffError::OutsideBranch);
    }
    let base = pair.base.commit.as_str();
    let head = pair.head.commit.as_str();
    let range = format!("{base}..{head}");
    let log = git
        .run(
            place,
            pinned_read(
                root,
                &[
                    "log",
                    "--no-show-signature",
                    "--no-notes",
                    LOG_FIELDS,
                    "-z",
                    &range,
                    "--",
                ],
            ),
        )
        .await?;
    let mut fields = std::str::from_utf8(&log.stdout)?.split_terminator('\0');
    let mut history = Vec::new();
    while let Some(id) = fields.next() {
        let commit_id = GitObjectId::new(id.to_owned()).ok_or(DiffError::Incomplete)?;
        let short_id = fields
            .next()
            .and_then(|value| GitShortObjectId::new(value.to_owned()))
            .ok_or(DiffError::Incomplete)?;
        let landed_at = fields
            .next()
            .and_then(|value| value.parse::<i64>().ok())
            .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
            .and_then(WireInstant::from_timestamp)
            .ok_or(DiffError::Incomplete)?;
        let agent_run = fields
            .next()
            .and_then(|trailer| RunId::new(trailer.trim()).ok());
        let subject = fields.next().ok_or(DiffError::Incomplete)?.to_owned();
        history.push((
            DiffCommit {
                commit_id,
                short_id,
                subject,
                landed_at,
                agent: None,
            },
            agent_run,
        ));
    }
    let includes = |id: &GitObjectId| history.iter().any(|(commit, _)| &commit.commit_id == id);
    let (from, to) = if let Some(range) = saved {
        let id = &range.head_commit_id;
        let original = &range.base_commit_id;
        if !includes(id) || original == id {
            return Err(DiffError::OutsideBranch);
        }
        // Accept a former branch interval only inside this authorized history.
        // A selected merge commit may have its first parent outside the interval.
        let fork = merge_base(git, place, root, base, id.as_str()).await?;
        if &fork != original
            && !(includes(original)
                && merge_base(git, place, root, original.as_str(), id.as_str()).await? == *original)
            && commit(git, place, root, &format!("{}^1", id.as_str())).await? != *original
        {
            return Err(DiffError::OutsideBranch);
        }
        (original.clone(), id)
    } else if let Some(id) = selected {
        if !includes(id) {
            return Err(DiffError::OutsideBranch);
        }
        let parent = commit(git, place, root, &format!("{}^1", id.as_str())).await?;
        (parent, id)
    } else {
        (
            merge_base(git, place, root, base, head).await?,
            &pair.head.commit,
        )
    };
    let mut files = read_patches(git, place, root, from.as_str(), to.as_str()).await?;
    if !files.is_empty()
        && *to == pair.head.commit
        && super::checkout_head(git, place, root).await?.as_ref() == Some(&pair.head.commit)
    {
        super::editor::offer_paths(git, place, root, &mut files).await?;
        let paths = files
            .iter()
            .filter(|file| file.open_file.is_some())
            .map(|file| file.path.as_str());
        let ids = working_blobs(git, place, root, paths).await?;
        let on_tip =
            super::checkout_head(git, place, root).await?.as_ref() == Some(&pair.head.commit);
        for (file, blob) in files
            .iter_mut()
            .filter(|file| file.open_file.is_some())
            .zip(ids)
        {
            if !on_tip || file.new_blob_id.as_ref() != Some(&blob) {
                file.open_file = None;
            } else if let Some((offer, _)) = &mut file.open_file {
                offer.version.commit = Some(ReviewFileCommit {
                    head: pair.head.commit.clone(),
                    blob,
                });
            }
        }
    }
    Ok(BranchChanges {
        post_image: to.clone(),
        base_commit_id: from,
        history,
        files,
    })
}

/// Find the common ancestor used for a branch comparison or a proposed request.
/// Fails on a Git read error or an invalid object name.
pub async fn merge_base(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    base: &str,
    head: &str,
) -> Result<GitObjectId, DiffError> {
    one_id(git, place, root, &["merge-base", base, head]).await
}

/// Ask Git for actual working blobs with clean filters, even on files marked assume-unchanged.
/// Fail if Git cannot respond with one object id per name.
pub(super) async fn working_blobs<'a>(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    paths: impl Iterator<Item = &'a str>,
) -> Result<Vec<GitObjectId>, DiffError> {
    let mut input = Vec::new();
    let mut count = 0;
    for path in paths {
        count += 1;
        // --stdin-paths takes one C-quoted name per line, including names with a newline.
        input.push(b'"');
        for byte in path.bytes() {
            match byte {
                b'"' | b'\\' => input.extend([b'\\', byte]),
                b'\n' => input.extend_from_slice(b"\\n"),
                b'\r' => input.extend_from_slice(b"\\r"),
                _ => input.push(byte),
            }
        }
        input.extend([b'"', b'\n']);
    }
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let call = GitCall::read(background_read(root, &["hash-object", "--stdin-paths"]));
    let answer = git.run(place, call.with_input(input)).await?;
    let ids = std::str::from_utf8(&answer.stdout)?
        .lines()
        .map(|id| GitObjectId::new(id.to_owned()).ok_or(DiffError::Incomplete))
        .collect::<Result<Vec<_>, _>>()?;
    if ids.len() != count {
        return Err(DiffError::Incomplete);
    }
    Ok(ids)
}
