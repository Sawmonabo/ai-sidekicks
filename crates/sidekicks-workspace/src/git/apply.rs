//! Apply an attempt to the whole checkout, preserving the person's index. Git checks the diff
//! against a copy of that index. Only the checked paths need checkpoint copies.

use std::collections::BTreeSet;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::folder::canonical_path::folder_key;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::wire::text::TextError;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use tempfile::TempDir;

use crate::git::GIT_ENTRY_NAME;
use crate::git::index_objects::read_stage_entry;
use crate::git::process::{GitCall, GitError, GitRunner, in_folder};
use crate::git::turn_snapshot::held_checkout::read_live_top_level;
use crate::git::worktree::reads::{read_tree_git_folder, unquote_git_text};

/// What kept a patch from applying.
#[derive(Debug, thiserror::Error)]
pub enum PatchError {
    /// A call to Git failed.
    #[error(transparent)]
    Git(#[from] GitError),
    /// Git could not apply the patch to any path.
    #[error("{0}")]
    Rejected(String),
    /// An unrepresentable path cannot be checkpointed or restored.
    #[error("the patch names a path that cannot be saved for undo")]
    Path,
    /// The path cannot be stored.
    #[error(transparent)]
    Text(#[from] TextError),
    /// The index could not be copied or the checkout could not be read.
    #[error(transparent)]
    Read(#[from] io::Error),
}

/// The paths skipped by the check and those left with conflicts by the merge.
pub struct PatchResult {
    /// Files Git could not apply, with no change made to them.
    pub skipped: Vec<FilesystemPath>,
    /// Files Git merged with conflict markers.
    pub conflicts: Vec<FilesystemPath>,
}

// A Linux scratch index is released with the channel that owns it.
enum Scratch {
    Native { _folder: TempDir },
    Distribution { _stream: WslStream },
}

async fn copy_index(git: &GitRunner, root: &Path) -> io::Result<(TempDir, PathBuf)> {
    let git_folder = read_tree_git_folder(git, None, root)
        .await
        .map_err(io::Error::other)?;
    let folder = tempfile::tempdir()?;
    let index = folder.path().join("index");
    tokio::fs::copy(git_folder.join("index"), &index).await?;
    Ok((folder, index))
}

/// Resolves the checkout, then waits for the caller's lock before copying the index.
pub(crate) async fn serve(git: &GitRunner, folder: &Path, mut stream: WslStream) -> io::Result<()> {
    let root = read_live_top_level(git, None, folder)
        .await
        .map_err(io::Error::other)?;
    stream.reply(&root).await?;
    stream.read_reply::<()>().await?;
    let (_scratch, index) = copy_index(git, &root).await?;
    stream.reply(&index).await?;
    tokio::io::copy(&mut stream, &mut tokio::io::sink()).await?;
    Ok(())
}

/// A checked patch and its own working index, held from the checks through the merge.
pub struct CheckedPatch<'hold> {
    _hold: KeyHold<'hold, PathBuf>,
    git: GitRunner,
    place: Option<Place>,
    root: PathBuf,
    index: PathBuf,
    _scratch: Scratch,
    diff: Vec<u8>,
    paths: BTreeSet<FilesystemPath>,
    skipped: Vec<FilesystemPath>,
}

impl<'hold> CheckedPatch<'hold> {
    /// Resolves the checkout and checks the whole patch, falling back to per-path checks only
    /// on failure. Fails before changing files if no path can be applied.
    pub async fn prepare(
        checkout_lock: &'hold KeyedLock<PathBuf>,
        git: GitRunner,
        place: Option<Place>,
        folder: &Path,
        diff: String,
    ) -> Result<Self, PatchError> {
        let (root, stream) = if let Some(Place::Wsl(distribution)) = &place {
            let request = crate::wsl::Request(crate::wsl::Work::PatchIndex(folder.into()));
            let mut stream = wsl::open(git.spawner(), distribution, &request).await?;
            (stream.read_reply::<PathBuf>().await?, Some(stream))
        } else {
            (
                read_live_top_level(&git, place.as_ref(), folder)
                    .await
                    .map_err(io::Error::other)?,
                None,
            )
        };
        let hold = checkout_lock
            .acquire(folder_key(&git, place.as_ref(), &root).await?)
            .await;
        let (index, scratch) = if let Some(mut stream) = stream {
            stream.reply(&()).await?;
            (
                stream.read_reply().await?,
                Scratch::Distribution { _stream: stream },
            )
        } else {
            let (folder, index) = copy_index(&git, &root).await?;
            (index, Scratch::Native { _folder: folder })
        };
        let mut checked = Self {
            _hold: hold,
            git,
            place,
            root,
            index,
            _scratch: scratch,
            diff: diff.into_bytes(),
            paths: BTreeSet::new(),
            skipped: Vec::new(),
        };
        // --check can write loose blobs for the three-way merge, but no checkout files.
        let check = checked
            .apply_command(&["--check", "--3way", "--numstat", "-z"], None)
            .await;
        match check {
            Ok(stats) => checked.paths = destinations(&stats)?,
            Err(GitError::Exited { stderr, .. }) => {
                let stats = checked.apply_command(&["--numstat", "-z"], None).await?;
                for path in destinations(&stats)? {
                    match checked
                        .apply_command(&["--check", "--3way"], Some(&path))
                        .await
                    {
                        Ok(_) => {
                            checked.paths.insert(path);
                        }
                        Err(GitError::Exited { .. }) => checked.skipped.push(path),
                        Err(error) => return Err(error.into()),
                    }
                }
                if checked.paths.is_empty() {
                    return Err(PatchError::Rejected(stderr));
                }
            }
            Err(error) => return Err(error.into()),
        }
        if checked.paths.is_empty() {
            return Err(PatchError::Rejected(
                "The patch has no changes to apply.".to_owned(),
            ));
        }
        checked.include_rename_sources()?;
        Ok(checked)
    }

    /// Every absolute path the merge can change, including both ends of each rename.
    pub fn paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.paths
            .iter()
            .map(|path| crate::wsl::join(self.place.as_ref(), &self.root, path.as_str()))
    }

    /// The top level that contains every path to be saved.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Applies the checked subset once. A nonzero exit without any unmerged entries in that
    /// subset is a failed application, even if Git printed some filenames during its checks.
    pub async fn apply(self) -> Result<PatchResult, PatchError> {
        let conflicts = match self.apply_command(&["--3way"], None).await {
            Ok(_) => Vec::new(),
            Err(GitError::Exited { stderr, .. }) => {
                let call = GitCall::read(in_folder(&self.root, &["ls-files", "-u", "-z"]))
                    .with_environment("GIT_INDEX_FILE", self.index.as_os_str());
                let entries = self.git.run(self.place.as_ref(), call).await?;
                let mut conflicts = BTreeSet::new();
                for entry in entries
                    .stdout
                    .split(|&byte| byte == 0)
                    .filter(|entry| !entry.is_empty())
                {
                    let entry = read_stage_entry(entry).ok_or(PatchError::Path)?;
                    if let Ok(name) = std::str::from_utf8(entry.path)
                        && let Some(path) = self.paths.iter().find(|path| path.as_str() == name)
                    {
                        conflicts.insert(path.clone());
                    }
                }
                if conflicts.is_empty() {
                    return Err(PatchError::Rejected(stderr));
                }
                conflicts.into_iter().collect()
            }
            Err(error) => return Err(error.into()),
        };
        Ok(PatchResult {
            skipped: self.skipped,
            conflicts,
        })
    }

    async fn apply_command(
        &self,
        options: &[&str],
        include: Option<&FilesystemPath>,
    ) -> Result<Vec<u8>, GitError> {
        let mut arguments = in_folder(&self.root, &["apply"]);
        arguments.extend(options.iter().map(std::ffi::OsString::from));
        if let Some(path) = include {
            arguments.push(format!("--include={}", literal_pattern(path.as_str())).into());
        } else if !options.contains(&"--check") {
            arguments.extend(self.skipped.iter().map(|path| {
                std::ffi::OsString::from(format!("--exclude={}", literal_pattern(path.as_str())))
            }));
        }
        let call = GitCall::read(arguments)
            .with_environment("GIT_INDEX_FILE", self.index.as_os_str())
            .with_input(self.diff.clone());
        Ok(self.git.run(self.place.as_ref(), call).await?.stdout)
    }

    // Git's NUL-separated numstat gives a rename's destination alone. Its extended headers
    // name both ends, C-quoted when needed. Unlike a copy, a rename removes its source.
    fn include_rename_sources(&mut self) -> Result<(), PatchError> {
        let mut source = None;
        for line in self.diff.split(|&byte| byte == b'\n') {
            if let Some(name) = line
                .strip_prefix(b"rename from ")
                .or_else(|| line.strip_prefix(b"rename old "))
            {
                source = Some(path_of(&unquote_git_text(name).ok_or(PatchError::Path)?)?);
            } else if let Some(name) = line
                .strip_prefix(b"rename to ")
                .or_else(|| line.strip_prefix(b"rename new "))
            {
                let target = path_of(&unquote_git_text(name).ok_or(PatchError::Path)?)?;
                let from = source.take().ok_or(PatchError::Path)?;
                if !self.skipped.contains(&target) {
                    self.paths.insert(from);
                }
            }
        }
        if source.is_some() {
            return Err(PatchError::Path);
        }
        Ok(())
    }
}

fn destinations(stats: &[u8]) -> Result<BTreeSet<FilesystemPath>, PatchError> {
    stats
        .split(|&byte| byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let path = entry
                .splitn(3, |&byte| byte == b'\t')
                .nth(2)
                .ok_or(PatchError::Path)?;
            path_of(path)
        })
        .collect()
}

fn path_of(bytes: &[u8]) -> Result<FilesystemPath, PatchError> {
    let name = std::str::from_utf8(bytes).map_err(io::Error::other)?;
    if !Path::new(name).components().all(|part| {
        matches!(part, Component::Normal(name) if !name.eq_ignore_ascii_case(std::ffi::OsStr::new(GIT_ENTRY_NAME)))
    }) {
        return Err(PatchError::Path);
    }
    Ok(FilesystemPath::new(name.to_owned())?)
}

fn literal_pattern(path: &str) -> String {
    let mut pattern = String::with_capacity(path.len());
    for character in path.chars() {
        if matches!(character, '*' | '?' | '[' | '\\') {
            pattern.push('\\');
        }
        pattern.push(character);
    }
    pattern
}
