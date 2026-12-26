//! Uncommitted changes, including untracked files. Only a private index receives intent-to-add
//! entries. A plain project's index starts with the session's first captured tree.

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::git::local::DiffFileUnreadableReason;
use sidekicks_contracts::git::local::summary::GitDiffSummaryResponse;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_store::data_folder::session_storage_folder;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{
    DiffError, FilePatch, NAME_STATUS_OPTIONS, OPTIONS, SUMMARY_OPTIONS, files, pinned_read,
    summary,
};
use crate::git::index_objects::read_stage_entry;
use crate::git::process::{
    GIT_OUTPUT_MAX_BYTES, GitCall, GitError, GitRunner, background_read, strip_line_end,
};
use crate::git::turn_snapshot::capture_folder::plain_capture_folder;
use crate::git::turn_snapshot::refs::build_session_start_ref;
use crate::git::worktree::reads::{read_current_branch, read_tree_git_folder};
use crate::wsl::{Request, Work, require_absolute};

/// The working folder and the exact commit it was compared against.
pub struct WorkingChanges {
    /// The current branch or the session start for a plain folder.
    pub base: String,
    /// The pinned commit, absent for plain folders and unborn branches.
    pub head: Option<GitObjectId>,
    /// The actual compared object, including a plain session's first capture
    /// or the empty tree of a branch with no commit.
    pub base_commit_id: GitObjectId,
    /// Every path in checkout order, including those Git could only identify.
    pub files: Vec<FilePatch>,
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
    fn folder(&self, data_folder: &Path) -> PathBuf {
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

struct Comparison {
    head: Option<GitObjectId>,
    base_commit_id: GitObjectId,
    output: Vec<u8>,
    unreadable: Vec<FilePatch>,
}

/// Read the working folder on the disk that owns the index. Plain projects supply the
/// daemon data folder and identity of the comparison tree.
pub async fn read_changes(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    plain: Option<(&Path, PlainCapture)>,
) -> Result<WorkingChanges, DiffError> {
    if let Some(Place::Wsl(place)) = place {
        let request = Request(Work::Changes(Query {
            root: root.to_owned(),
            plain: plain.map(|(_, capture)| capture),
            summary_paths: None,
        }));
        let mut stream = wsl::open(git.spawner(), place, &request).await?;
        let (base, head, base_commit_id, count): (String, Option<GitObjectId>, GitObjectId, usize) =
            stream.read_reply().await?;
        let mut files = Vec::new();
        let mut remaining = GIT_OUTPUT_MAX_BYTES;
        for _ in 0..count {
            let (mut file, length): (FilePatch, usize) = stream.read_reply().await?;
            remaining = remaining
                .checked_sub(length)
                .ok_or(GitError::OutputTooLarge {
                    bound: GIT_OUTPUT_MAX_BYTES,
                })?;
            file.patch.resize(length, 0);
            stream.read_exact(&mut file.patch).await?;
            files.push(file);
        }
        return Ok(WorkingChanges {
            base,
            head,
            base_commit_id,
            files,
        });
    }
    let capture = plain.map(|(data, capture)| capture.folder(data));
    local_read_changes(git, place, root, capture.as_deref()).await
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

/// Answers with counts alone or streams each patch separately so the whole diff never
/// has to fit in one JSON frame. Fails if the checkout or stream cannot be read.
pub(crate) async fn serve(git: &GitRunner, query: Query, mut stream: WslStream) -> io::Result<()> {
    require_absolute(&query.root)?;
    let data = &wsl::guest_folders(git.spawner())?.mounted_data;
    let folder = query.plain.map(|capture| capture.folder(data));
    if let Some(include_paths) = query.summary_paths {
        let counts = local_summary(git, None, &query.root, folder.as_deref(), include_paths)
            .await
            .map_err(io::Error::other)?;
        return stream.reply(&counts).await;
    }
    let changes = local_read_changes(git, None, &query.root, folder.as_deref())
        .await
        .map_err(io::Error::other)?;
    stream
        .reply(&(
            changes.base,
            changes.head,
            changes.base_commit_id,
            changes.files.len(),
        ))
        .await?;
    for file in changes.files {
        stream.reply(&(&file, file.patch.len())).await?;
        stream.write_all(&file.patch).await?;
    }
    Ok(())
}

async fn local_read_changes(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    plain: Option<&Path>,
) -> Result<WorkingChanges, DiffError> {
    let base = if plain.is_some() {
        "Session start".to_owned()
    } else {
        read_current_branch(git, place, root)
            .await?
            .unwrap_or_else(|| "HEAD".to_owned())
    };
    let comparison = compare(git, place, root, plain, OPTIONS).await?;
    let mut changes = files(&comparison.output)?;
    if !comparison.unreadable.is_empty() {
        changes.extend(comparison.unreadable);
        changes.sort_by(|left, right| left.path.cmp(&right.path));
    }
    Ok(WorkingChanges {
        base,
        head: comparison.head,
        base_commit_id: comparison.base_commit_id,
        files: changes,
    })
}

async fn local_summary(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    plain: Option<&Path>,
    include_paths: bool,
) -> Result<GitDiffSummaryResponse, DiffError> {
    let comparison = compare(git, place, root, plain, SUMMARY_OPTIONS).await?;
    summary(&comparison.output, comparison.unreadable, include_paths)
}

async fn compare(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    plain: Option<&Path>,
    options: &[&str],
) -> Result<Comparison, DiffError> {
    // A tracked-only comparison never writes an index, so it needs no scratch copy.
    let untracked = if plain.is_none() {
        let list = GitCall::read(background_read(
            root,
            &["ls-files", "-z", "--others", "--exclude-standard"],
        ));
        Some(git.run(place, list).await?.stdout)
    } else {
        None
    };
    let scratch = if untracked.as_ref().is_some_and(Vec::is_empty) {
        None
    } else {
        Some(
            tokio::task::spawn_blocking(tempfile::tempdir)
                .await
                .map_err(io::Error::other)??,
        )
    };
    let index = scratch.as_ref().map(|folder| folder.path().join("index"));
    let configured = |mut call: GitCall| {
        if let Some(index) = &index {
            call = call.with_environment("GIT_INDEX_FILE", index);
        }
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
        let base = git
            .run(
                place,
                configured(pinned_read(
                    root,
                    &["rev-parse", "--verify", "--end-of-options", &name],
                )),
            )
            .await?;
        let revision = std::str::from_utf8(&strip_line_end(base.stdout))?.to_owned();
        git.run(
            place,
            configured(pinned_read(root, &["read-tree", &revision])),
        )
        .await?;
        (revision, None)
    } else {
        if let Some(index) = &index {
            let folder = read_tree_git_folder(git, place, root).await?;
            let current = folder.join("index");
            if tokio::fs::try_exists(&current).await? {
                tokio::fs::copy(&current, index).await?;
            }
        }
        let head = super::checkout_head(git, place, root).await?;
        let revision = if let Some(head) = &head {
            head.as_str().to_owned()
        } else {
            // An unborn branch compares to Git's empty tree in this repository's object format.
            let empty = git
                .run(
                    place,
                    command(&["hash-object", "-t", "tree", "--stdin"]).with_input(Vec::new()),
                )
                .await?;
            std::str::from_utf8(&strip_line_end(empty.stdout))?.to_owned()
        };
        (revision, head)
    };
    let mut excludes = Vec::new();
    // Plain projects have no conflicts and their session capture includes ignored paths.
    let others = if let Some(others) = untracked {
        for path in unmerged_paths(git, place, root, index.as_deref()).await? {
            excludes.push(format!(":(top,literal,exclude){path}"));
        }
        others
    } else {
        git.run(place, command(&["ls-files", "-z", "--others"]))
            .await?
            .stdout
    };
    let mut new_paths = Vec::new();
    let mut unreadable = Vec::new();
    for name in others
        .split(|&byte| byte == 0)
        .filter(|name| !name.is_empty())
    {
        let path = std::str::from_utf8(name)?;
        if let Some(reason) = problem(&root.join(path)).await? {
            unreadable.push(unread_path(path, b'A', reason));
        } else {
            new_paths.extend_from_slice(name);
            new_paths.push(0);
        }
    }
    if !new_paths.is_empty() {
        let mut arguments = vec!["--literal-pathspecs", "add", "--intent-to-add"];
        if plain.is_some() {
            arguments.push("--force");
        }
        arguments.extend(["--pathspec-file-nul", "--pathspec-from-file=-"]);
        let add = command(&arguments).with_input(new_paths);
        git.run(place, add).await?;
    }
    let comparison = |options: &[&str], skip: &[String]| {
        let mut arguments = options.to_vec();
        arguments.extend([revision.as_str(), "--"]);
        arguments.extend(skip.iter().map(String::as_str));
        command(&arguments)
    };
    let output = match git.run(place, comparison(options, &excludes)).await {
        Ok(output) => output,
        Err(error) if error.exit_code().is_some() => {
            let names = git
                .run(place, comparison(NAME_STATUS_OPTIONS, &excludes))
                .await?;
            let mut fields = names.stdout.split(|&byte| byte == 0);
            let held = excludes.len();
            while let Some(status) = fields.next().and_then(|word| word.first()) {
                let name = fields.next().ok_or(DiffError::Incomplete)?;
                let path = std::str::from_utf8(name)?;
                if let Some(reason) = problem(&root.join(path)).await? {
                    excludes.push(format!(":(top,literal,exclude){path}"));
                    unreadable.push(unread_path(path, *status, reason));
                }
            }
            if held == excludes.len() {
                return Err(error.into());
            }
            git.run(place, comparison(options, &excludes)).await?
        }
        Err(error) => return Err(error.into()),
    };
    Ok(Comparison {
        head,
        base_commit_id: GitObjectId::new(revision).ok_or(DiffError::Incomplete)?,
        output: output.stdout,
        unreadable,
    })
}

/// Paths with unmerged index entries, relative to the checkout. Review can name its private
/// index. Undo checks the real one immediately before changing files.
pub async fn unmerged_paths(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    index: Option<&Path>,
) -> Result<Vec<String>, DiffError> {
    let mut call = GitCall::read(background_read(root, &["ls-files", "--unmerged", "-z"]));
    if let Some(index) = index {
        call = call.with_environment("GIT_INDEX_FILE", index);
    }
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

async fn problem(file: &Path) -> Result<Option<DiffFileUnreadableReason>, std::io::Error> {
    let check: Result<_, std::io::Error> = async {
        let metadata = tokio::fs::symlink_metadata(file).await?;
        if metadata.is_file() {
            tokio::fs::File::open(file).await?;
            Ok(None)
        } else if metadata.is_symlink() {
            Ok(None)
        } else {
            Ok(Some(DiffFileUnreadableReason::NotRegularFile))
        }
    }
    .await;
    match check {
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            Ok(Some(DiffFileUnreadableReason::PermissionDenied))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        result => result,
    }
}

fn unread_path(path: &str, status: u8, reason: DiffFileUnreadableReason) -> FilePatch {
    FilePatch {
        path: path.to_owned(),
        regular: false,
        open_file: None,
        status,
        old_path: None,
        patch: Vec::new(),
        binary: false,
        old_blob_id: None,
        new_blob_id: None,
        mode_changed: false,
        unreadable: Some(reason),
    }
}
