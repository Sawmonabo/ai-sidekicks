//! Branch comparisons pinned to the two resolved commits. Commit authorship comes only from
//! Git's interpretation of the trailers.

use std::ops::Range;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::git::hosting::ChangeRequestIdentity;
use sidekicks_contracts::git::local::DiffCommit;
use sidekicks_contracts::git::shared::{GitShortObjectId, HostingAddress};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::{GitDiffRange, GitObjectId, ReviewFileCommit};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_std::utf8_stream::Utf8StreamDecoder;

use super::catalog::{BATCH_SIZE, Fields, FileStream, stream_patches};
use super::{DiffError, FilePatch, one_id, pinned_read};
use crate::git::process::{GitCall, GitRunner, GitStorage, background_read};
use crate::git::worktree::reads::{
    BRANCH_REF_PREFIX, REMOTE_REF_PREFIX, UpstreamDistanceRead, read_branch_figures,
    read_current_branch, read_ref_heads, read_remote_default_ref,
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
    /// The merge base or first parent that the files were compared against.
    pub base_commit_id: GitObjectId,
    /// Newest first, each with its run if named by the commit.
    pub history: History,
    /// Changes since the fork point or since the selected commit's parent.
    pub files: FileStream,
}

/// The original log and one bounded reader over it.
pub struct History {
    /// The selected commit, or the tip when comparing the entire branch.
    pub post_image: GitObjectId,
    checked_out: bool,
    fields: Fields,
    source: GitStorage,
    has_continuations: bool,
}

/// A commit with a UTF-8 subject prefix and the exact original subject range.
#[derive(Serialize, Deserialize)]
pub struct HistoryEntry {
    /// The displayed commit, with its agent assigned by the service.
    pub commit: DiffCommit,
    /// The complete subject in the immutable Git selection.
    pub subject: Range<usize>,
}

impl HistoryEntry {
    /// Total subject bytes when the displayed prefix needs a continuation.
    pub fn continuation(&self) -> Option<SafeInt<1>> {
        (self.commit.subject.len() < self.subject.len()).then(|| {
            SafeInt::new(self.subject.len() as u64)
                .expect("a continued subject fits in the selection")
        })
    }
}

/// Only selections with long subjects retain the original log after indexing.
pub struct Subjects(GitStorage);

impl Subjects {
    /// Read a byte window within the selected subject. Fail on invalid offsets or disk errors.
    pub async fn read(
        &self,
        span: Range<usize>,
        offset: usize,
        length: usize,
    ) -> Result<Vec<u8>, DiffError> {
        if offset >= span.len() || length == 0 {
            return Err(DiffError::Incomplete);
        }
        let start = span.start + offset;
        let count = length
            .min(span.end - start)
            .min(sidekicks_contracts::jsonrpc::page::PAGE_MAX_BYTES);
        Ok(self.0.bytes(start..start + count).await?)
    }
}

impl History {
    /// Only the checked-out tip can issue editor offers.
    pub fn checked_out_tip(&self) -> Option<&GitObjectId> {
        self.checked_out.then_some(&self.post_image)
    }

    /// Parse a bounded batch and retain each run trailer exactly when Git reports one id.
    /// Empty marks the end. Malformed or incomplete records fail the whole comparison.
    pub async fn next_batch(&mut self) -> Result<Vec<(HistoryEntry, Option<RunId>)>, DiffError> {
        let mut entries = Vec::new();
        let fields = &mut self.fields;
        while entries.len() < BATCH_SIZE && !fields.at_end().await? {
            let commit_id = GitObjectId::new(fields.field().await?).ok_or(DiffError::Incomplete)?;
            let short_id =
                GitShortObjectId::new(fields.field().await?).ok_or(DiffError::Incomplete)?;
            let landed_at = fields
                .field()
                .await?
                .parse::<i64>()
                .ok()
                .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
                .and_then(WireInstant::from_timestamp)
                .ok_or(DiffError::Incomplete)?;
            let run = agent_run(fields).await?;
            let (subject, span) = fields.prefix(4096).await?;
            let commit = DiffCommit {
                commit_id,
                short_id,
                subject,
                landed_at,
                agent: None,
            };
            let entry = HistoryEntry {
                commit,
                subject: span,
            };
            self.has_continuations |= entry.continuation().is_some();
            entries.push((entry, run));
        }
        Ok(entries)
    }

    /// Keep the immutable byte source when a subject did not fit in its catalog row.
    pub fn subjects(self) -> Option<Subjects> {
        self.has_continuations.then_some(Subjects(self.source))
    }
}

// Only one UUID after trimming is a run. Leading or trailing whitespace and
// additional trailers can be arbitrarily long, even across block boundaries.
async fn agent_run(fields: &mut Fields) -> Result<Option<RunId>, DiffError> {
    let mut decoder = Utf8StreamDecoder::default();
    let mut id = String::new();
    let mut ended = false;
    let mut invalid = false;
    fields
        .visit(|bytes| {
            decoder.push(bytes, |part| {
                for c in part.chars() {
                    if c.is_whitespace() {
                        ended |= !id.is_empty();
                    } else if ended || id.len() >= uuid::fmt::Hyphenated::LENGTH {
                        invalid = true;
                        return;
                    } else {
                        id.push(c);
                    }
                }
            });
        })
        .await?;
    Ok(if invalid { None } else { RunId::new(&id).ok() })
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

// The picker can show an empty comparison. A review requires a distinct base and
// must not substitute a different branch if the checkout switched to its base.
#[derive(Clone, Copy)]
enum Comparison {
    Picker,
    Review,
}

/// A bound root or a worktree opened on an existing branch records that branch as
/// both ends. Compare the original names here, before consulting the current HEAD.
pub fn recorded_base(base: String, head: &str) -> Option<String> {
    (local_name(&base) != local_name(head)).then_some(base)
}

/// Reads the session's branch and resolves its chosen or recorded base. A repository without a
/// recorded base prefers the remote's default, then main or master, then the newest other branch.
pub async fn local_branches(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    base: Option<String>,
) -> Result<BranchPair, DiffError> {
    local_pair(git, place, root, base, Comparison::Picker).await
}

/// Pin a review's base tip only after confirming Git can compare the two histories.
/// Fails on a missing or unusable base, including unrelated or shallow histories.
pub async fn review_base(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    base: Option<String>,
) -> Result<GitObjectId, DiffError> {
    let pair = local_pair(git, place, root, base, Comparison::Review).await?;
    merge_base(
        git,
        place,
        root,
        pair.base.commit.as_str(),
        pair.head.commit.as_str(),
    )
    .await?;
    Ok(pair.base.commit)
}

fn local_name(reference: &str) -> &str {
    reference
        .strip_prefix(BRANCH_REF_PREFIX)
        .unwrap_or(reference)
}

async fn local_pair(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    base: Option<String>,
    comparison: Comparison,
) -> Result<BranchPair, DiffError> {
    let branch = read_current_branch(git, place, root).await?;
    let name = branch.as_deref().unwrap_or("HEAD");
    let preferred = match base {
        Some(base) if matches!(comparison, Comparison::Review) && local_name(&base) == name => {
            return Err(DiffError::OutsideBranch);
        }
        Some(base) => Some((base, None)),
        None => read_remote_default_ref(git, place, root)
            .await?
            .map(|(branch, reference)| (branch, Some(reference))),
    };
    let (base, reference) =
        if let Some((base, remote)) = preferred.filter(|(base, _)| local_name(base) != name) {
            let reference = base_reference(git, place, root, &base, remote, comparison).await?;
            (base, reference)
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
            match branches.into_iter().next() {
                Some(candidate) => {
                    let reference = format!("{BRANCH_REF_PREFIX}{}", candidate.name);
                    (candidate.name, reference)
                }
                None if matches!(comparison, Comparison::Review) => {
                    return Err(DiffError::OutsideBranch);
                }
                None => (name.to_owned(), "HEAD".to_owned()),
            }
        };
    let head = commit(git, place, root, "HEAD").await?;
    let base_id = commit(git, place, root, &reference).await?;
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

// Short branch names must beat same-named tags. A remote default can supply
// the recorded branch when that branch has no local copy.
async fn base_reference(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    base: &str,
    default: Option<String>,
    comparison: Comparison,
) -> Result<String, DiffError> {
    if default.is_none()
        && (base.starts_with("refs/") || GitObjectId::new(base.to_owned()).is_some())
    {
        return Ok(base.to_owned());
    }
    let local = format!("{BRANCH_REF_PREFIX}{base}");
    let remote = format!("{REMOTE_REF_PREFIX}{base}");
    let heads = read_ref_heads(
        git,
        place,
        root,
        &[&local, &remote],
        UpstreamDistanceRead::Skipped,
    )
    .await?;
    if heads.contains_key(&local) {
        return Ok(local);
    }
    if let Some(default) = default {
        return Ok(default);
    }
    if heads.contains_key(&remote) {
        return Ok(remote);
    }
    if let Some((branch, reference)) = read_remote_default_ref(git, place, root).await?
        && branch == base
    {
        return Ok(reference);
    }
    match comparison {
        Comparison::Picker => Ok(base.to_owned()),
        Comparison::Review => Err(DiffError::OutsideBranch),
    }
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
    if let Some(range) = saved {
        let same_request = match &range.request_url {
            Some(url) => ChangeRequestIdentity::from_url(url)
                .is_some_and(|request| pair.request_url.as_ref() == Some(&request.url)),
            None => pair.request_url.is_none(),
        };
        if selected.is_some() || !same_request {
            return Err(DiffError::OutsideBranch);
        }
    }
    let base = pair.base.commit.as_str();
    let head = pair.head.commit.as_str();
    let range = format!("{base}..{head}");
    let log = git
        .spool(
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
    let source = log.finish().await?;
    let target = selected.or_else(|| saved.map(|range| &range.head_commit_id));
    let mut history = History {
        post_image: target.unwrap_or(&pair.head.commit).clone(),
        checked_out: false,
        fields: Fields::new(source.clone()),
        source,
        has_continuations: false,
    };
    // Authorize a narrowed comparison before any object outside the two tips is read.
    let mut includes_head = false;
    let mut includes_base = false;
    if let Some(target) = target {
        loop {
            let entries = history.next_batch().await?;
            if entries.is_empty() {
                break;
            }
            for (entry, _) in entries {
                let id = entry.commit.commit_id;
                includes_head |= *target == id;
                includes_base |= saved.is_some_and(|range| range.base_commit_id == id);
            }
        }
        history.fields = Fields::new(history.source.clone());
    }
    let from = if let Some(range) = saved {
        let id = &range.head_commit_id;
        let original = &range.base_commit_id;
        if !includes_head || original == id {
            return Err(DiffError::OutsideBranch);
        }
        // Accept a former branch interval only inside this authorized history.
        // A selected merge commit may have its first parent outside the interval.
        let fork = merge_base(git, place, root, base, id.as_str()).await?;
        if &fork != original
            && !(includes_base
                && merge_base(git, place, root, original.as_str(), id.as_str()).await? == *original)
            && commit(git, place, root, &format!("{}^1", id.as_str())).await? != *original
        {
            return Err(DiffError::OutsideBranch);
        }
        original.clone()
    } else if let Some(id) = selected {
        if !includes_head {
            return Err(DiffError::OutsideBranch);
        }
        commit(git, place, root, &format!("{}^1", id.as_str())).await?
    } else {
        merge_base(git, place, root, base, head).await?
    };
    let to = &history.post_image;
    let files = stream_patches(git, place, root, from.as_str(), to.as_str()).await?;
    history.checked_out =
        !files.is_empty() && *to == pair.head.commit && is_current(git, place, root, to).await?;
    Ok(BranchChanges {
        base_commit_id: from,
        history,
        files,
    })
}

/// Retain offers only for a tip still checked out after the last batch. Git failures propagate.
pub async fn is_current(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    tip: &GitObjectId,
) -> Result<bool, DiffError> {
    Ok(super::checkout_head(git, place, root).await?.as_ref() == Some(tip))
}

/// Offer this batch only where a working blob matches its committed post-image.
/// The caller rechecks the tip after the last batch. File and Git failures propagate.
pub async fn offer_tip(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    tip: &GitObjectId,
    files: &mut [FilePatch],
) -> Result<(), DiffError> {
    super::editor::offer_paths(git, place, root, files).await?;
    let paths = files
        .iter()
        .filter(|file| file.open_file.is_some())
        .map(|file| file.path.as_str());
    let ids = working_blobs(git, place, root, paths).await?;
    for (file, blob) in files
        .iter_mut()
        .filter(|file| file.open_file.is_some())
        .zip(ids)
    {
        if file.new_blob_id.as_ref() != Some(&blob) {
            file.open_file = None;
        } else if let Some((offer, _)) = &mut file.open_file {
            offer.version.commit = Some(ReviewFileCommit {
                head: tip.clone(),
                blob,
            });
        }
    }
    Ok(())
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
        input.extend_from_slice(b"\"\n");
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
