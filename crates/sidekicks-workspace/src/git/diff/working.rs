//! Uncommitted changes, including untracked files. Only a private index receives intent-to-add
//! entries. A plain project's index starts with the session's first captured tree.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::TryFutureExt as _;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use sidekicks_contracts::git::local::DiffFileUnreadableReason;
use sidekicks_contracts::git::local::summary::GitDiffSummaryResponse;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{
    FileFacts, HeldFolder, RegularFileOpen, check_private_run_folder, create_new_file,
    entry_identity, file_facts_of, open_regular_file, real_path,
};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::random_hex::random_hex;
use sidekicks_store::data_folder::session_storage_folder;
use tokio::io::AsyncWriteExt as _;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::catalog::{self, BATCH_SIZE, Fields, FileStream};
use super::{
    DiffError, FilePatch, NAME_STATUS_OPTIONS, OPTIONS, SUMMARY_OPTIONS, Summary, pinned_read,
};
use crate::git::index_objects::{open_index_file, read_stage_entry};
use crate::git::process::{
    GIT_COMMAND_TIMEOUT, GIT_OUTPUT_MAX_BYTES, GitCall, GitError, GitOutput, GitRead, GitRunner,
    GitSpool, background_read, strip_line_end,
};
use crate::git::turn_snapshot::capture_folder::plain_capture_folder;
use crate::git::turn_snapshot::refs::build_session_start_ref;
use crate::git::turn_snapshot::service::SCRATCH_INDEX_NAME_BYTES;
use crate::git::worktree::reads::{read_current_branch, read_tree_git_folder};
use crate::wsl::{Request, Work, require_absolute};

/// The working folder and the exact commit it was compared against.
pub struct WorkingChanges<T> {
    /// The current branch or the session start for a plain folder.
    pub base: String,
    /// The pinned commit, absent for plain folders and unborn branches.
    pub head: Option<GitObjectId>,
    /// The actual compared object, including a plain session's first capture
    /// or the empty tree of a branch with no commit.
    pub base_commit_id: GitObjectId,
    /// Every path in checkout order, including those Git could only identify.
    pub files: T,
}

/// The session's private comparison tree in a project with no Git history.
#[derive(Serialize, Deserialize)]
pub struct PlainCapture {
    /// The session holding the first capture.
    pub session_id: SessionId,
    /// The mount lineage that names the capture folder.
    pub lineage_id: RepoMountId,
}

impl PlainCapture {
    pub(super) fn folder(&self, data_folder: &Path) -> PathBuf {
        plain_capture_folder(
            &session_storage_folder(data_folder, &self.session_id),
            self.lineage_id,
        )
    }
}

/// The guest reads the same mounted session storage as the snapshot writer
/// and uses a local scratch folder. No Windows paths cross.
#[derive(Serialize, Deserialize)]
pub(crate) struct Query {
    root: PathBuf,
    plain: Option<PlainCapture>,
    summary_paths: Option<bool>,
}

struct Comparison<T> {
    head: Option<GitObjectId>,
    base_commit_id: GitObjectId,
    state: T,
    unreadable: [GitSpool; 2],
}

/// Read the working folder on the disk that owns the index. Plain projects supply the
/// daemon data folder and identity of the comparison tree.
pub async fn read_changes(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    plain: Option<(&Path, PlainCapture)>,
) -> Result<WorkingChanges<Vec<FilePatch>>, DiffError> {
    let selected = stream_changes(git, place, root, plain).await?;
    Ok(WorkingChanges {
        base: selected.base,
        head: selected.head,
        base_commit_id: selected.base_commit_id,
        files: selected.files.collect().await?,
    })
}

/// Stream changes from the owning disk. Fail on a Git, transport, storage or checkout error.
pub async fn stream_changes(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    plain: Option<(&Path, PlainCapture)>,
) -> Result<WorkingChanges<FileStream>, DiffError> {
    let (base, comparison) = if let Some(Place::Wsl(place)) = place {
        let request = Request(Work::Changes(Query {
            root: root.to_owned(),
            plain: plain.map(|(_, capture)| capture),
            summary_paths: None,
        }));
        let stream = wsl::open(git.spawner(), place, &request).await?;
        // One deadline for the comparison and its entire transfer. Dropping this stream
        // cancels the guest operation, including a read stopped in the middle of a patch.
        let bound = GIT_COMMAND_TIMEOUT + wsl::CALL_DEADLINE;
        timeout(bound, receive_changes(git, stream))
            .await
            .map_err(|_elapsed| GitError::TimedOut { timeout: bound })??
    } else {
        let capture = plain.map(|(data, capture)| capture.folder(data));
        local_read_changes(git, place, root, capture.as_deref()).await?
    };
    let files = catalog::stream(comparison.state)
        .await?
        .with_unreadable(Unreadable::open(comparison.unreadable).await?);
    Ok(WorkingChanges {
        base,
        head: comparison.head,
        base_commit_id: comparison.base_commit_id,
        files,
    })
}

async fn receive_changes(
    git: &GitRunner,
    mut stream: WslStream,
) -> Result<(String, Comparison<GitSpool>), DiffError> {
    let (base, head, base_commit_id) = stream.read_reply().await?;
    let unreadable = [
        GitSpool::receive(git, &mut stream).await?,
        GitSpool::receive(git, &mut stream).await?,
    ];
    let state = GitSpool::receive(git, &mut stream).await?;
    Ok((
        base,
        Comparison {
            head,
            base_commit_id,
            state,
            unreadable,
        },
    ))
}

/// Reads the working comparison's totals without generating or transferring patches.
/// Returns the same checkout and Git errors as [`read_changes`].
pub async fn read_summary(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    plain: Option<(&Path, PlainCapture)>,
    include_paths: bool,
) -> Result<GitDiffSummaryResponse, DiffError> {
    if let Some(Place::Wsl(place)) = place {
        let request = Request(Work::Changes(Query {
            root: root.to_owned(),
            plain: plain.map(|(_, capture)| capture),
            summary_paths: Some(include_paths),
        }));
        return Ok(wsl::request(git.spawner(), place, &request).await?);
    }
    let capture = plain.map(|(data, capture)| capture.folder(data));
    local_summary(git, place, root, capture.as_deref(), include_paths).await
}

/// Answer with counts alone or the selected Git stream plus unreadable paths.
/// Fail if the checkout, scratch file or distribution stream cannot be read.
pub(crate) async fn serve(git: &GitRunner, query: Query, mut stream: WslStream) -> io::Result<()> {
    require_absolute(&query.root)?;
    let data = &wsl::guest_folders(git.spawner())?.mounted_data;
    let folder = query.plain.map(|capture| capture.folder(data));
    if let Some(include_paths) = query.summary_paths {
        let counts = local_summary(git, None, &query.root, folder.as_deref(), include_paths)
            .await
            .map_err(io::Error::other)?;
        return timeout(wsl::CALL_DEADLINE, stream.reply(&counts)).await?;
    }
    let (base, changes) = local_read_changes(git, None, &query.root, folder.as_deref())
        .await
        .map_err(io::Error::other)?;
    timeout(wsl::CALL_DEADLINE, async {
        stream
            .reply(&(base, changes.head, changes.base_commit_id))
            .await?;
        for unreadable in changes.unreadable {
            unreadable.send(&mut stream).await?;
        }
        changes.state.send(&mut stream).await
    })
    .await?
}

// Acquire this on the owning disk before the first Git read. The open handle also
// distinguishes a checkout replaced at the same path while a disk read was stalled.
async fn selected_checkout(root: &Path) -> io::Result<HeldFolder> {
    read_within_ceiling(root, |root| {
        let selected = HeldFolder::open(root)?;
        selected.require_named_entry(root)?;
        Ok(selected)
    })
    .await
}

async fn local_read_changes(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    plain: Option<&Path>,
) -> Result<(String, Comparison<GitSpool>), DiffError> {
    let checkout = selected_checkout(root).await?;
    let base = if plain.is_some() {
        "Session start".to_owned()
    } else {
        read_current_branch(git, place, root)
            .await?
            .unwrap_or_else(|| "HEAD".to_owned())
    };
    let comparison = compare(git, place, root, checkout, plain, OPTIONS, || {
        GitSpool::capture(git)
    })
    .await?;
    Ok((base, comparison))
}

async fn local_summary(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    plain: Option<&Path>,
    include_paths: bool,
) -> Result<GitDiffSummaryResponse, DiffError> {
    let checkout = selected_checkout(root).await?;
    let comparison = compare(
        git,
        place,
        root,
        checkout,
        plain,
        SUMMARY_OPTIONS,
        async || {
            Ok((
                Ok(Summary::new(include_paths)),
                GitRead::Records {
                    bound_total: include_paths,
                    consume: Summary::consume,
                },
            ))
        },
    )
    .await?;
    let mut summary = comparison.state?;
    let mut extra = Unreadable::open(comparison.unreadable).await?;
    if include_paths && extra.bytes > GIT_OUTPUT_MAX_BYTES {
        return Err(GitError::OutputTooLarge {
            bound: GIT_OUTPUT_MAX_BYTES,
        }
        .into());
    }
    while let Some(file) = extra.next().await? {
        summary.add(&file.path, 0, 0)?;
    }
    summary.finish()
}

fn require_active(stop: &CancellationToken) -> io::Result<()> {
    if stop.is_cancelled() {
        return Err(ErrorKind::Interrupted.into());
    }
    Ok(())
}

/// Only the last owner can remove the folder. A copy worker or a started Git
/// tree may still need it after the comparison stops waiting.
pub(super) struct Scratch {
    path: PathBuf,
    held: Arc<HeldFolder>,
    retained: AtomicBool,
}

impl Scratch {
    /// Create a private comparison folder or fail if ownership cannot be established.
    pub(super) async fn create() -> io::Result<Arc<Self>> {
        read_within_ceiling(&std::env::temp_dir(), |parent| {
            let parent = real_path(parent)?;
            let name = random_hex(SCRATCH_INDEX_NAME_BYTES).map_err(io::Error::other)?;
            let held =
                HeldFolder::open(&parent)?.create_held_private_child(&parent, name.as_ref())?;
            let scratch = Arc::new(Self {
                path: parent.join(name),
                held: Arc::new(held),
                retained: AtomicBool::new(false),
            });
            scratch.verify()?;
            Ok(scratch)
        })
        .await
    }

    fn verify(&self) -> io::Result<()> {
        self.held.require_named_entry(&self.path)?;
        check_private_run_folder(&self.path).map_err(io::Error::other)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.retained.load(Ordering::Acquire) {
            tracing::warn!("a comparison index was retained because Git exit was unconfirmed");
            return;
        }
        let held = Arc::clone(&self.held);
        let path = std::mem::take(&mut self.path);
        let remove = move || {
            if let Err(error) = held.remove_tree(&path, None) {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "a private comparison index could not be removed"
                );
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(remove)),
            Err(_outside_runtime) => remove(),
        }
    }
}

/// Keep a private index through Git's exit, including on a failed or canceled read.
pub(super) async fn run_comparison<T: Send + 'static>(
    git: &GitRunner,
    place: Option<&Place>,
    scratch: Option<&Arc<Scratch>>,
    mut call: GitCall,
    (state, read): (T, GitRead<T>),
) -> Result<(GitOutput, T), GitError> {
    if let Some(folder) = scratch {
        call = call.with_environment("GIT_INDEX_FILE", folder.path.join("index"));
    } else if matches!(read, GitRead::Buffered) {
        return Ok((git.run(place, call).await?, state));
    }
    // WSL enters here in the guest. Both kinds of index use the same local record reader.
    let selected = scratch.cloned();
    git.run_checked_read(
        call,
        scratch.cloned(),
        async move {
            let Some(selected) = selected else {
                return Ok(());
            };
            let path = selected.path.clone();
            read_within_ceiling(&path, move |_| selected.verify()).await
        },
        |pending| {
            if let Some(folder) = pending {
                folder.retained.store(true, Ordering::Release);
            }
        },
        state,
        read,
    )
    .await
}

// Keep the original handle through ls-files, any scratch copy, and the final diff.
// An absent index is also a selection, including on an unborn branch.
struct SelectedIndex {
    path: PathBuf,
    source: Option<(Arc<File>, FileFacts)>,
}

impl SelectedIndex {
    async fn observe(path: &Path) -> io::Result<Self> {
        read_within_ceiling(path, |path| {
            let source = match open_index_file(path)? {
                None => None,
                Some(file) => {
                    let facts = file_facts_of(&file)?;
                    if entry_identity(path)?.identity != facts.identity {
                        return Err(changed_index());
                    }
                    Some((Arc::new(file), facts))
                }
            };
            Ok(Self {
                path: path.to_owned(),
                source,
            })
        })
        .await
    }

    async fn verify(&self) -> io::Result<()> {
        let current = Self::observe(&self.path).await?;
        if self.source.as_ref().map(|(_, facts)| facts)
            != current.source.as_ref().map(|(_, facts)| facts)
        {
            return Err(changed_index());
        }
        Ok(())
    }

    async fn seed(&self, scratch: Arc<Scratch>) -> io::Result<()> {
        let Some((source, facts)) = self.source.clone() else {
            return Ok(());
        };
        let stop = CancellationToken::new();
        let _cancel = stop.clone().drop_guard();
        read_within_ceiling(&self.path, move |live| {
            require_active(&stop)?;
            scratch.verify()?;
            let mut target = create_new_file(&scratch.path.join("index"), 0o600)?;
            let mut remaining = facts.size;
            while remaining > 0 {
                require_active(&stop)?;
                let length = remaining.min(ARTIFACT_CHUNK_MAX_BYTES as u64);
                if io::copy(&mut source.as_ref().take(length), &mut target)? != length {
                    return Err(ErrorKind::UnexpectedEof.into());
                }
                remaining -= length;
            }
            require_active(&stop)?;
            if file_facts_of(&source)? != facts || entry_identity(live)?.identity != facts.identity
            {
                return Err(changed_index());
            }
            Ok(())
        })
        .await
    }
}

fn changed_index() -> io::Error {
    io::Error::other("Git's index changed during the comparison")
}

// Git diff accepts exclusions only as command arguments. Keep this exceptional
// in-memory list within the buffered read budget even when the listing is spooled.
#[derive(Default)]
struct Exclusions {
    paths: Vec<String>,
    bytes: usize,
}

impl Exclusions {
    fn push(&mut self, path: &str) -> Result<(), DiffError> {
        let argument = format!(":(top,literal,exclude){path}");
        self.bytes += argument.len() + 1;
        if self.bytes > GIT_OUTPUT_MAX_BYTES {
            return Err(GitError::OutputTooLarge {
                bound: GIT_OUTPUT_MAX_BYTES,
            }
            .into());
        }
        self.paths.push(argument);
        Ok(())
    }
}

async fn compare<T: Send + 'static>(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    checkout: HeldFolder,
    plain: Option<&Path>,
    options: &[&str],
    reader: impl AsyncFn() -> Result<(T, GitRead<T>), GitError>,
) -> Result<Comparison<T>, DiffError> {
    // A tracked-only comparison never writes an index, so it needs no scratch copy.
    let mut excludes = Exclusions::default();
    let (live, untracked) = if plain.is_none() {
        let git_folder = read_tree_git_folder(git, place, root).await?;
        let live = SelectedIndex::observe(&git_folder.join("index")).await?;
        let list = GitCall::read(background_read(
            root,
            &["ls-files", "-z", "--others", "--exclude-standard"],
        ));
        let others = git.spool(place, list).await?.finish().await?;
        for path in unmerged_paths(git, place, root).await? {
            excludes.push(&path)?;
        }
        live.verify().await?;
        (Some(live), Some(others))
    } else {
        (None, None)
    };
    let scratch = if untracked.as_ref().is_some_and(|storage| storage.len() == 0) {
        None
    } else {
        let folder = Scratch::create().await?;
        if let Some(live) = &live {
            live.seed(Arc::clone(&folder)).await?;
        }
        Some(folder)
    };
    let run = |call| {
        run_comparison(git, place, scratch.as_ref(), call, ((), GitRead::Buffered))
            .map_ok(|(output, ())| output)
    };
    let configured = |mut call: GitCall| {
        if let Some(folder) = plain {
            call = call
                .with_environment("GIT_DIR", folder)
                .with_environment("GIT_WORK_TREE", root);
        }
        call
    };
    let command = |arguments: &[&str]| configured(GitCall::read(background_read(root, arguments)));
    let (revision, head) = if plain.is_some() {
        let name = build_session_start_ref();
        let base = run(configured(pinned_read(
            root,
            &["rev-parse", "--verify", "--end-of-options", &name],
        )))
        .await?;
        let revision = std::str::from_utf8(&strip_line_end(base.stdout))?.to_owned();
        run(configured(pinned_read(root, &["read-tree", &revision]))).await?;
        (revision, None)
    } else {
        let head = super::checkout_head(git, place, root).await?;
        let revision = if let Some(head) = &head {
            head.as_str().to_owned()
        } else {
            // An unborn branch compares to Git's empty tree in this repository's object format.
            let empty =
                run(command(&["hash-object", "-t", "tree", "--stdin"]).with_input(Vec::new()))
                    .await?;
            std::str::from_utf8(&strip_line_end(empty.stdout))?.to_owned()
        };
        (revision, head)
    };
    // Plain projects have no conflicts and their session capture includes ignored paths.
    let listing = async |call| {
        let (_, spool) = run_comparison(
            git,
            place,
            scratch.as_ref(),
            call,
            GitSpool::capture(git).await?,
        )
        .await?;
        Ok::<_, DiffError>(spool.finish().await?)
    };
    let others = if let Some(others) = untracked {
        others
    } else {
        listing(command(&["ls-files", "-z", "--others"])).await?
    };
    let mut unreadable = [GitSpool::new(git).await?, GitSpool::new(git).await?];
    let mut arguments = vec!["--literal-pathspecs", "add", "--intent-to-add"];
    if plain.is_some() {
        arguments.push("--force");
    }
    arguments.extend(["--pathspec-file-nul", "--pathspec-from-file=-"]);
    {
        let mut fields = Fields::new(others);
        let mut new_paths = Vec::new();
        while !fields.at_end().await? {
            check_paths(
                root,
                &mut fields,
                PathList::Untracked(&mut new_paths),
                &mut unreadable[0],
            )
            .await?;
            if new_paths.len() >= ARTIFACT_CHUNK_MAX_BYTES
                || !new_paths.is_empty() && fields.at_end().await?
            {
                run(command(&arguments).with_input(std::mem::take(&mut new_paths))).await?;
            }
        }
    }
    let comparison = |options: &[&str], skip: &[String]| {
        let mut arguments = options.to_vec();
        arguments.extend([revision.as_str(), "--"]);
        arguments.extend(skip.iter().map(String::as_str));
        command(&arguments)
    };
    // A failed attempt may have already printed records. Retry with fresh state.
    let attempt = async |skip: &[String]| {
        run_comparison(
            git,
            place,
            scratch.as_ref(),
            comparison(options, skip),
            reader().await?,
        )
        .await
    };
    let (_, state) = match attempt(&excludes.paths).await {
        Ok(output) => output,
        Err(error) if error.exit_code().is_some() => {
            let names = listing(comparison(NAME_STATUS_OPTIONS, &excludes.paths)).await?;
            let mut fields = Fields::new(names);
            let held = excludes.paths.len();
            while !fields.at_end().await? {
                check_paths(
                    root,
                    &mut fields,
                    PathList::NameStatus(&mut excludes),
                    &mut unreadable[1],
                )
                .await?;
            }
            if held == excludes.paths.len() {
                return Err(error.into());
            }
            attempt(&excludes.paths).await?
        }
        Err(error) => return Err(error.into()),
    };
    if let Some(live) = live {
        live.verify().await?;
    }
    read_within_ceiling(root, move |root| checkout.require_named_entry(root)).await?;
    Ok(Comparison {
        head,
        base_commit_id: GitObjectId::new(revision).ok_or(DiffError::Incomplete)?,
        state,
        unreadable,
    })
}

/// Paths with unmerged entries in the live index, relative to the checkout.
/// Both Review and Undo use Git's own stage listing. Git and decoding errors propagate.
pub async fn unmerged_paths(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
) -> Result<Vec<String>, DiffError> {
    let call = GitCall::read(background_read(root, &["ls-files", "--unmerged", "-z"]));
    let conflicts = git.run(place, call).await?;
    let mut paths: Vec<String> = Vec::new();
    for row in conflicts
        .stdout
        .split(|&byte| byte == 0)
        .filter(|row| !row.is_empty())
    {
        let entry = read_stage_entry(row).ok_or(DiffError::Incomplete)?;
        let path = std::str::from_utf8(entry.path)?;
        if paths.last().is_none_or(|last| last != path) {
            paths.push(path.to_owned());
        }
    }
    Ok(paths)
}

/// Files affected by a branch move, including a commit that left the working files alone.
/// An unborn branch on either side has no tree, so every path in the other tree changed.
pub async fn committed_paths(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    before: Option<&GitObjectId>,
    after: Option<&GitObjectId>,
) -> Result<Vec<String>, DiffError> {
    let arguments = match (before, after) {
        (Some(old), Some(new)) => background_read(
            root,
            &[
                "diff-tree",
                "--no-commit-id",
                "--no-renames",
                "-r",
                "-z",
                "--name-only",
                old.as_str(),
                new.as_str(),
                "--",
            ],
        ),
        (Some(head), None) | (None, Some(head)) => background_read(
            root,
            &["ls-tree", "-r", "-z", "--name-only", head.as_str(), "--"],
        ),
        (None, None) => return Ok(Vec::new()),
    };
    let output = git.run(place, GitCall::read(arguments)).await?;
    std::str::from_utf8(&output.stdout)
        .map(|names| names.split_terminator('\0').map(str::to_owned).collect())
        .map_err(DiffError::from)
}

// Untracked names feed intent-to-add. A failed diff supplies status/name pairs
// so a retry can exclude only the paths we have confirmed are unreadable.
enum PathList<'a> {
    Untracked(&'a mut Vec<u8>),
    NameStatus(&'a mut Exclusions),
}

async fn check_paths(
    root: &Path,
    fields: &mut Fields,
    mut list: PathList<'_>,
    unreadable: &mut GitSpool,
) -> Result<(), DiffError> {
    let stop = CancellationToken::new();
    let _cancel = stop.clone().drop_guard();
    let mut batch = Vec::new();
    while batch.len() < BATCH_SIZE && !fields.at_end().await? {
        let status = match list {
            PathList::Untracked(_) => b'A',
            PathList::NameStatus(_) => fields
                .field()
                .await?
                .bytes()
                .next()
                .ok_or(DiffError::Incomplete)?,
        };
        let path = fields.field().await?;
        if !crate::git::is_checkout_path(Path::new(&path)) {
            return Err(DiffError::Incomplete);
        }
        batch.push((status, path));
    }
    let checked = read_within_ceiling(root, move |root| {
        batch
            .into_iter()
            .map(|(status, path)| {
                require_active(&stop)?;
                let reason = problem(root, Path::new(&path), &stop)?;
                Ok((status, path, reason))
            })
            .collect::<io::Result<Vec<_>>>()
    })
    .await?;
    for (status, path, reason) in checked {
        if let Some(reason) = reason {
            if let PathList::NameStatus(excludes) = &mut list {
                excludes.push(&path)?;
            }
            let record = serde_json::to_vec(&(status, reason)).map_err(io::Error::other)?;
            unreadable.write_all(&record).await?;
            unreadable.write_u8(0).await?;
            unreadable.write_all(path.as_bytes()).await?;
            unreadable.write_u8(0).await?;
        } else if let PathList::Untracked(new_paths) = &mut list {
            new_paths.extend_from_slice(path.as_bytes());
            new_paths.push(0);
        }
    }
    Ok(())
}

fn problem(
    root: &Path,
    relative: &Path,
    stop: &CancellationToken,
) -> io::Result<Option<DiffFileUnreadableReason>> {
    let check = std::fs::symlink_metadata(root.join(relative)).and_then(|metadata| {
        if metadata.is_symlink() {
            return Ok(None);
        }
        if !metadata.is_file() {
            return Ok(Some(DiffFileUnreadableReason::NotRegularFile));
        }
        // A pipe or link can replace a regular file between inspection and open.
        require_active(stop)?;
        match open_regular_file(root, relative)? {
            RegularFileOpen::Opened(_) | RegularFileOpen::Gone => Ok(None),
            RegularFileOpen::Link | RegularFileOpen::SpecialFile => {
                Ok(Some(DiffFileUnreadableReason::NotRegularFile))
            }
        }
    });
    match check {
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            Ok(Some(DiffFileUnreadableReason::PermissionDenied))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        result => result,
    }
}

fn unread_path(path: String, status: u8, reason: DiffFileUnreadableReason) -> FilePatch {
    FilePatch {
        path,
        regular: false,
        open_file: None,
        status,
        old_path: None,
        patch: super::Patch::default(),
        binary: false,
        old_blob_id: None,
        new_blob_id: None,
        mode_changed: false,
        unreadable: Some(reason),
    }
}

// Keep a single lookahead for each Git-ordered list and one batch of completed patches.
pub(super) struct Unreadable {
    pub(super) bytes: usize,
    lists: [(Fields, Option<FilePatch>); 2],
    pub(super) pending: VecDeque<FilePatch>,
    ahead: Option<FilePatch>,
}

impl Unreadable {
    async fn open([added, tracked]: [GitSpool; 2]) -> io::Result<Self> {
        let added = added.finish().await?;
        let tracked = tracked.finish().await?;
        Ok(Self {
            bytes: added.len() + tracked.len(),
            lists: [(Fields::new(added), None), (Fields::new(tracked), None)],
            pending: VecDeque::new(),
            ahead: None,
        })
    }

    async fn next(&mut self) -> Result<Option<FilePatch>, DiffError> {
        for (fields, next) in &mut self.lists {
            if next.is_some() || fields.at_end().await? {
                continue;
            }
            let (status, reason): (u8, DiffFileUnreadableReason) =
                serde_json::from_str(&fields.field().await?).map_err(io::Error::other)?;
            let path = fields.field().await?;
            if path.is_empty() || !matches!(status, b'A' | b'D' | b'M' | b'T') {
                return Err(DiffError::Incomplete);
            }
            *next = Some(unread_path(path, status, reason));
        }
        let index = match (&self.lists[0].1, &self.lists[1].1) {
            (Some(first), Some(second)) => usize::from(first.path > second.path),
            (None, _) => 1,
            _ => 0,
        };
        Ok(self.lists[index].1.take())
    }

    pub(super) async fn merge(&mut self, files: &mut Vec<FilePatch>) -> Result<(), DiffError> {
        self.pending.extend(files.drain(..));
        let exhausted = self.pending.is_empty();
        while files.len() < BATCH_SIZE && (exhausted || !self.pending.is_empty()) {
            if self.ahead.is_none() {
                self.ahead = self.next().await?;
            }
            if self.ahead.as_ref().is_some_and(|next| {
                self.pending
                    .front()
                    .is_none_or(|file| next.path < file.path)
            }) {
                files.push(self.ahead.take().expect("selected unreadable entry"));
            } else if let Some(file) = self.pending.pop_front() {
                files.push(file);
            } else {
                break;
            }
        }
        Ok(())
    }
}
