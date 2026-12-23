//! The names in a repository's git folder a sandboxed command must not write, as every driver's
//! sandbox composes its fence from them: the folders and files git runs a program from; the main
//! checkout's own state, fenced only where it exists, since a fence over a missing name puts an
//! empty file there that git reads as state; the files that can switch on a program, whose empty
//! placeholder git ignores; the submodule folder, which the session's start makes so a fence binds
//! a folder; and the shared folders every checkout's own git writes.

use std::io;
use std::path::{Path, PathBuf};

use sidekicks_platforms::{entry_identity, wsl::process_path};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_workspace::git::GIT_ENTRY_NAME;
use sidekicks_workspace::git::worktree::reads::own_worktree_record;

use crate::wsl::GuestHome;

/// The folder of the repository's hooks, which git runs as programs.
pub const HOOKS_FOLDER_NAME: &str = "hooks";

/// The repository's settings file, whose settings can name a program git runs.
pub const CONFIG_FILE_NAME: &str = "config";

/// The main checkout's state a session in a linked worktree must not write, relative to the git
/// folder: its current branch, its index and its reflog.
pub const MAIN_CHECKOUT_STATE_NAMES: [&str; 3] = ["HEAD", "index", "logs/HEAD"];

/// The attributes file inside the git folder, which can switch on a filter the person's own
/// settings define.
pub const ATTRIBUTES_FILE_NAME: &str = "info/attributes";

/// The alternates file, which moves where git reads objects from.
pub const ALTERNATES_FILE_NAME: &str = "objects/info/alternates";

/// The grafts file, which rewrites the parents git reads for a commit.
pub const GRAFTS_FILE_NAME: &str = "info/grafts";

/// The folder holding each submodule's own git folder, whose `config` and `hooks` git runs from.
pub const SUBMODULE_FOLDER_NAME: &str = "modules";

/// The folders git shares between every checkout of a repository and writes for a commit, a
/// branch, a fetch or a reflog entry, relative to the git folder.
pub const SHARED_WRITABLE_FOLDER_NAMES: [&str; 4] = ["objects", "refs", "logs", "info"];

/// Where a session works in its repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionCheckout {
    /// A linked worktree of its own: the main checkout's state is the person's.
    LinkedWorktree,
    /// The repository's own checkout: its state is the session's own.
    RepositoryCheckout,
}

/// A session's Git paths. Convert host paths to the provider's spelling at the sandbox boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtectedGitNames {
    /// The common git folder, in the spelling used by the provider.
    pub common_folder: PathBuf,
    /// The session's own verified record, where it has one, in the daemon's spelling.
    pub worktree_record: Option<PathBuf>,
    /// The working tree's git entry in the daemon's spelling.
    pub pointer: PathBuf,
    /// Where the session works.
    pub checkout: SessionCheckout,
    /// The hooks folder.
    pub hooks_folder: PathBuf,
    /// The settings file.
    pub config_file: PathBuf,
    /// Each of [`MAIN_CHECKOUT_STATE_NAMES`] that exists when read, in a linked worktree only; a
    /// missing one is never listed, and in the repository's own checkout none is.
    pub main_checkout_state: Vec<PathBuf>,
    /// The attributes file, listed whether or not it exists.
    pub attributes_file: PathBuf,
    /// The alternates file, listed whether or not it exists.
    pub alternates_file: PathBuf,
    /// The grafts file, listed whether or not it exists.
    pub grafts_file: PathBuf,
    /// The submodule folder, which the session's start makes where it is absent.
    pub submodule_folder: PathBuf,
    /// The shared folders a commit, a branch or a fetch writes.
    pub shared_writable_folders: Vec<PathBuf>,
}

impl SessionCheckout {
    /// Where a session in `working_directory` works, against its repository's common git folder:
    /// in the repository's own checkout the working folder's `.git` entry is that folder itself,
    /// compared as the same entry on disk, so a link or another spelling of either reads alike. A
    /// working folder with no `.git` entry is not the repository's own checkout. Reads the file
    /// system, so it runs on the blocking pool. Fails with the read's error for any other answer.
    pub fn read(working_directory: &Path, git_common_folder: &Path) -> io::Result<Self> {
        let git_entry = match entry_identity(&working_directory.join(GIT_ENTRY_NAME)) {
            Ok(git_entry) => git_entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self::LinkedWorktree);
            }
            Err(error) => return Err(error),
        };
        let common_folder = entry_identity(git_common_folder)?;
        Ok(if git_entry.identity == common_folder.identity {
            Self::RepositoryCheckout
        } else {
            Self::LinkedWorktree
        })
    }
}

/// The protected names of the session in `working_directory`, whose repository's common git folder
/// is `git_common_folder`. Reads the file system without following a link, so it runs on the
/// blocking pool. Fails with the read's error for any answer but not found.
pub fn read_protected_git_names(
    working_directory: &Path,
    git_common_folder: &Path,
) -> io::Result<ProtectedGitNames> {
    let checkout = SessionCheckout::read(working_directory, git_common_folder)?;
    let mut main_checkout_state = Vec::new();
    if checkout == SessionCheckout::LinkedWorktree {
        for name in MAIN_CHECKOUT_STATE_NAMES {
            let path = git_common_folder.join(name);
            if is_present(&path)? {
                main_checkout_state.push(path);
            }
        }
    }
    let mut names = ProtectedGitNames::from_checkout(
        working_directory,
        git_common_folder,
        checkout,
        main_checkout_state,
    );
    if checkout == SessionCheckout::LinkedWorktree {
        // A shared name redirected to another checkout must never grant write access there.
        let mut writable = Vec::new();
        for folder in names.shared_writable_folders {
            match entry_identity(&folder) {
                Ok(entry) if !entry.is_folder => continue,
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => writable.push(folder),
            }
        }
        names.shared_writable_folders = writable;
    }
    Ok(names)
}

impl ProtectedGitNames {
    fn from_checkout(
        working_directory: &Path,
        git_common_folder: &Path,
        checkout: SessionCheckout,
        main_checkout_state: Vec<PathBuf>,
    ) -> Self {
        Self {
            common_folder: process_path(git_common_folder).into(),
            worktree_record: None,
            pointer: working_directory.join(GIT_ENTRY_NAME),
            checkout,
            hooks_folder: git_common_folder.join(HOOKS_FOLDER_NAME),
            config_file: git_common_folder.join(CONFIG_FILE_NAME),
            main_checkout_state,
            attributes_file: git_common_folder.join(ATTRIBUTES_FILE_NAME),
            alternates_file: git_common_folder.join(ALTERNATES_FILE_NAME),
            grafts_file: git_common_folder.join(GRAFTS_FILE_NAME),
            submodule_folder: git_common_folder.join(SUBMODULE_FOLDER_NAME),
            shared_writable_folders: SHARED_WRITABLE_FOLDER_NAMES
                .iter()
                .map(|name| git_common_folder.join(name))
                .collect(),
        }
    }

    /// A linked worktree's sandbox paths for tests without a checkout on disk.
    #[cfg(any(test, feature = "test-support"))]
    pub fn test_worktree(working_directory: &Path, common: &Path) -> Self {
        Self::from_checkout(
            working_directory,
            common,
            SessionCheckout::LinkedWorktree,
            Vec::new(),
        )
    }

    /// Reads the sandbox's Git paths on the disk containing the checkout, including the verified
    /// worktree record. Fails if a protected path cannot be inspected.
    pub async fn read(
        working_directory: &Path,
        common: Option<&Path>,
        guest: Option<&GuestHome>,
    ) -> io::Result<Option<Self>> {
        let Some(common) = common else {
            return Ok(None);
        };
        let host = |path: &Path| guest.map_or_else(|| path.to_owned(), |home| home.host_path(path));
        let working = host(working_directory);
        let common = host(common);
        let mut names = read_within_ceiling(&common, move |folder| {
            read_protected_git_names(&working, folder)
        })
        .await?;
        if names.checkout == SessionCheckout::LinkedWorktree {
            names.worktree_record = own_worktree_record(&names.pointer, &common).await?;
        }
        Ok(Some(names))
    }

    /// The protected files and folders shared by both providers. A missing operation marker
    /// stays absent because binding it would put the main checkout into that operation.
    pub fn protected_paths(&self) -> impl Iterator<Item = &Path> {
        [
            &self.hooks_folder,
            &self.config_file,
            &self.attributes_file,
            &self.alternates_file,
            &self.grafts_file,
            &self.submodule_folder,
        ]
        .into_iter()
        .chain(&self.main_checkout_state)
        .map(PathBuf::as_path)
    }
}

// Whether anything is at `path`, a link included.
fn is_present(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}
