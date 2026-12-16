//! Uncommitted changes, including untracked files. Only a private index receives intent-to-add
//! entries. A plain project's index starts with the session's first captured tree.

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_store::data_folder::session_storage_folder;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::git::process::{GIT_OUTPUT_MAX_BYTES, GitError};
use crate::git::turn_snapshot::capture_folder::plain_capture_folder;
use crate::wsl::{Request, Work, require_absolute};

use sidekicks_contracts::git::local::DiffFileUnreadableReason;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;

use super::{DiffError, FilePatch, OPTIONS, files};
use crate::git::index_objects::read_stage_entry;
use crate::git::process::{GitCall, GitRunner, background_read, strip_line_end};
use crate::git::turn_snapshot::refs::build_session_start_ref;
use crate::git::worktree::reads::{read_current_branch, read_tree_git_folder};

/// The working folder and the exact commit the private index compared against.
pub struct WorkingChanges {
    /// The current branch or the session start for a plain folder.
    pub base: String,
    /// The pinned commit, absent for plain folders and unborn branches.
    pub head: Option<GitObjectId>,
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

/// The guest uses its own session storage and scratch folder. No Windows paths cross.
#[derive(Serialize, Deserialize)]
pub(crate) struct Query {
    root: PathBuf,
    plain: Option<PlainCapture>,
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
        }));
        let mut stream = wsl::open(git.spawner(), place, &request).await?;
        let (base, head, count): (String, Option<GitObjectId>, usize) = stream.read_reply().await?;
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
        return Ok(WorkingChanges { base, head, files });
    }
    let capture = plain.map(|(data, capture)| capture.folder(data));
    local_read_changes(git, place, root, capture.as_deref()).await
}

/// Send the metadata of each file separately and stream the patch bytes. Binary patches
/// and large comparisons never need to fit in one JSON frame.
pub(crate) async fn serve(git: &GitRunner, query: Query, mut stream: WslStream) -> io::Result<()> {
    require_absolute(&query.root)?;
    let data = &wsl::guest_folders(git.spawner())?.data;
    let folder = query.plain.map(|capture| capture.folder(data));
    let changes = local_read_changes(git, None, &query.root, folder.as_deref())
        .await
        .map_err(io::Error::other)?;
    stream
        .reply(&(changes.base, changes.head, changes.files.len()))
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
    let scratch = tempfile::tempdir()?;
    let index = scratch.path().join("index");
    let private = |arguments: &[&str]| {
        let mut call = GitCall::read(background_read(root, arguments))
            .with_environment("GIT_INDEX_FILE", &index);
        if let Some(folder) = plain {
            call = call
                .with_environment("GIT_DIR", folder)
                .with_environment("GIT_WORK_TREE", root);
        }
        call
    };
    let (base, revision, head) = if plain.is_some() {
        let revision = build_session_start_ref();
        git.run(place, private(&["read-tree", &revision])).await?;
        ("Session start".to_owned(), revision, None)
    } else {
        let folder = read_tree_git_folder(git, place, root).await?;
        let current = folder.join("index");
        if tokio::fs::try_exists(&current).await? {
            tokio::fs::copy(&current, &index).await?;
        }
        let answer = git
            .run(
                place,
                private(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]),
            )
            .await;
        let (hash, has_commit) = match answer {
            Ok(answer) => (answer.stdout, true),
            // An unborn branch compares to Git's empty tree in this repository's object format.
            Err(error) if error.exit_code() == Some(1) => {
                let empty = git
                    .run(
                        place,
                        private(&["hash-object", "-t", "tree", "--stdin"]).with_input(Vec::new()),
                    )
                    .await?;
                (empty.stdout, false)
            }
            Err(error) => return Err(error.into()),
        };
        let name = read_current_branch(git, place, root)
            .await?
            .unwrap_or_else(|| "HEAD".to_owned());
        let revision = std::str::from_utf8(&strip_line_end(hash))?.to_owned();
        let head = has_commit
            .then(|| GitObjectId::new(revision.clone()).ok_or(DiffError::Incomplete))
            .transpose()?;
        (name, revision, head)
    };
    let mut excludes = Vec::new();
    let conflicts = git
        .run(place, private(&["ls-files", "--unmerged", "-z"]))
        .await?;
    for row in conflicts
        .stdout
        .split(|&byte| byte == 0)
        .filter(|row| !row.is_empty())
    {
        let entry = read_stage_entry(row).ok_or(DiffError::Incomplete)?;
        let path = std::str::from_utf8(entry.path)?;
        let skip = format!(":(top,literal,exclude){path}");
        if excludes.last() != Some(&skip) {
            excludes.push(skip);
        }
    }
    let others = git
        .run(
            place,
            private(&["ls-files", "-z", "--others", "--exclude-standard"]),
        )
        .await?;
    let mut new_paths = Vec::new();
    let mut unreadable = Vec::new();
    for name in others
        .stdout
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
        let add = private(&[
            "--literal-pathspecs",
            "add",
            "--intent-to-add",
            "--pathspec-file-nul",
            "--pathspec-from-file=-",
        ])
        .with_input(new_paths);
        git.run(place, add).await?;
    }
    let comparison = |options: &[&str], skip: &[String]| {
        let mut arguments = options.to_vec();
        arguments.extend([revision.as_str(), "--"]);
        arguments.extend(skip.iter().map(String::as_str));
        private(&arguments)
    };
    let output = match git.run(place, comparison(OPTIONS, &excludes)).await {
        Ok(output) => output,
        Err(error) if error.exit_code().is_some() => {
            let names = git
                .run(
                    place,
                    comparison(&["diff", "--no-renames", "--name-status", "-z"], &excludes),
                )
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
            git.run(place, comparison(OPTIONS, &excludes)).await?
        }
        Err(error) => return Err(error.into()),
    };
    let mut changes = files(&output.stdout)?;
    if !unreadable.is_empty() {
        changes.extend(unreadable);
        changes.sort_by(|left, right| left.path.cmp(&right.path));
    }
    Ok(WorkingChanges {
        base,
        head,
        files: changes,
    })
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
