//! What a provider's sandbox leaves in a repository's git folder and in a session's working folder
//! after its commands, as names; what one of those names held at a session's start; and the rule
//! that removes one: only a name nothing held at the start, and only while it still has the form a
//! sandbox leaves, an empty file no one may write, an empty folder, or a folder holding only the
//! sandbox's own empty marker folder. The one exception is a top-level `commondir` that is not a
//! folder, which git never makes in a main git folder, so one absent at the start is removed
//! whatever it holds. Anything else with content is the person's and is kept.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_platforms::{EntryIdentity, entry_identity};
use strum::{IntoStaticStr, VariantArray};

use crate::git_folder::protected_set::{
    ALTERNATES_FILE_NAME, ATTRIBUTES_FILE_NAME, GRAFTS_FILE_NAME, SUBMODULE_FOLDER_NAME,
};

/// The top-level file that would point git at another common folder.
const TOP_COMMONDIR_NAME: &str = "commondir";

/// The names a sandbox leaves in a linked worktree's own record under the git folder, relative to
/// it: Claude Code's stub and folders, and the folders Codex's sandbox mounts in a root it writes.
const WORKTREE_RECORD_LEFTOVER_NAMES: [&str; 7] = [
    "config.worktree",
    "glab-cli",
    "NOTES_MERGE_WORKTREE",
    ".agents",
    ".aws",
    ".codex",
    ".git",
];

/// The empty folder Claude Code's sandbox leaves inside a folder it bound.
const SANDBOX_MARKER_FOLDER_NAME: &str = ".claude-sandbox-noreplace";

/// The names a sandbox leaves in the git folder, relative to it, each folder's inner names before
/// it, so a removal empties a folder before the folder is weighed: Claude Code's stubs, markers and
/// placeholders, the folders Codex's sandbox mounts under each root it writes, and the app's own
/// empty submodule folder.
const GIT_FOLDER_LEFTOVER_NAMES: [&str; 39] = [
    TOP_COMMONDIR_NAME,
    "config.lock",
    "config.worktree",
    ALTERNATES_FILE_NAME,
    ATTRIBUTES_FILE_NAME,
    GRAFTS_FILE_NAME,
    "branches",
    "remotes",
    "lfs/tmp/.claude-sandbox-noreplace",
    "lfs/tmp",
    "lfs/.claude-sandbox-noreplace",
    "lfs",
    "glab-cli",
    "NOTES_MERGE_WORKTREE",
    "objects/info/commit-graphs/.claude-sandbox-noreplace",
    "objects/info/commit-graphs",
    "objects/info/.claude-sandbox-noreplace",
    "info/.claude-sandbox-noreplace",
    SUBMODULE_FOLDER_NAME,
    ".agents",
    ".aws",
    ".codex",
    ".git",
    "objects/.agents",
    "objects/.aws",
    "objects/.codex",
    "objects/.git",
    "refs/.agents",
    "refs/.aws",
    "refs/.codex",
    "refs/.git",
    "logs/.agents",
    "logs/.aws",
    "logs/.codex",
    "logs/.git",
    "info/.agents",
    "info/.aws",
    "info/.codex",
    "info/.git",
];

/// The names a sandbox leaves in the session's working folder, relative to it, inner names first:
/// Claude Code's placeholders for the files it keeps from a command, and the folders Codex's
/// sandbox mounts.
const WORKING_FOLDER_LEFTOVER_NAMES: [&str; 22] = [
    ".claude/.cc-writes",
    ".claude/settings.json",
    ".claude/settings.local.json",
    ".claude/agents",
    ".claude/commands",
    ".claude/hooks",
    ".claude/skills",
    ".claude",
    ".bashrc",
    ".bash_profile",
    ".profile",
    ".zshrc",
    ".zprofile",
    ".gitconfig",
    ".gitmodules",
    ".idea",
    ".vscode",
    ".mcp.json",
    ".ripgreprc",
    ".agents",
    ".aws",
    ".codex",
];

/// What kind of entry a name held, as a start record keeps it.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, IntoStaticStr, VariantArray,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum EntryKind {
    /// A regular file.
    File,
    /// A folder itself, not a link to one.
    Folder,
    /// A symbolic link or a junction.
    Link,
    /// Anything else: a socket, a pipe, a device.
    Other,
}

/// What one name held when it was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryFacts {
    /// Its kind.
    pub kind: EntryKind,
    /// Its length in bytes, as the system reports it.
    pub size: u64,
    /// Which entry it was.
    pub identity: EntryIdentity,
}

/// One leftover name as a start record holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedEntry {
    /// The name, absolute.
    pub path: PathBuf,
    /// What it held at the start; `None` where nothing was there.
    pub facts_at_start: Option<EntryFacts>,
}

/// What the sweep did with one recorded name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeftoverOutcome {
    /// Something was there at the start, so it is the person's and was not looked at.
    ExistedAtStart,
    /// Nothing is there now.
    Gone,
    /// It held a leftover's form, or it was a top-level `commondir`, and was removed.
    Removed,
    /// It holds content or has no leftover's form, so it is kept.
    NotLeftover,
}

/// Every leftover name of a session in `working_directory`, whose repository's common git folder is
/// `git_common_folder` and, in a linked worktree, whose own record under it is `worktree_record`,
/// absolute, each folder's inner names before it.
pub fn leftover_paths(
    git_common_folder: &Path,
    worktree_record: Option<&Path>,
    working_directory: &Path,
) -> Vec<PathBuf> {
    let record_names = worktree_record.into_iter().flat_map(|record| {
        WORKTREE_RECORD_LEFTOVER_NAMES
            .iter()
            .map(move |name| record.join(name))
    });
    GIT_FOLDER_LEFTOVER_NAMES
        .iter()
        .map(|name| git_common_folder.join(name))
        .chain(record_names)
        .chain(
            WORKING_FOLDER_LEFTOVER_NAMES
                .iter()
                .map(|name| working_directory.join(name)),
        )
        .collect()
}

/// What `path` holds now, read without following a link; `None` where nothing is there, a parent
/// that is not a folder included. Fails with the read's error for any other answer.
pub fn read_entry_facts(path: &Path) -> io::Result<Option<EntryFacts>> {
    let entry = match entry_identity(path) {
        Ok(entry) => entry,
        Err(error) if is_absent(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let file_type = entry.metadata.file_type();
    let kind = if file_type.is_symlink() {
        EntryKind::Link
    } else if entry.is_folder {
        EntryKind::Folder
    } else if file_type.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    };
    Ok(Some(EntryFacts {
        kind,
        size: entry.metadata.len(),
        identity: entry.identity,
    }))
}

/// Removes `entry` where its record says nothing was there at the start and it still has a
/// leftover's form, or it is the top-level `commondir` of `git_common_folder` and not a folder. A
/// file's leftover form is a sandbox's placeholder: empty and not writable, so an empty file git,
/// the person or a checked-out branch made, which is writable, is kept. Removes only with
/// single-entry calls, never a whole tree, so a file written into a folder while it is weighed
/// fails the removal rather than going with it. Fails with the read's or the removal's error.
pub fn sweep_entry(entry: &RecordedEntry, git_common_folder: &Path) -> io::Result<LeftoverOutcome> {
    if entry.facts_at_start.is_some() {
        return Ok(LeftoverOutcome::ExistedAtStart);
    }
    let path = entry.path.as_path();
    // A recorded folder can have been replaced by a link into another checkout since the
    // record was taken. Never remove a name through that link.
    for parent in path.ancestors().skip(1) {
        match entry_identity(parent) {
            Ok(entry) if entry.is_folder => {}
            Ok(_) => return Ok(LeftoverOutcome::NotLeftover),
            Err(error) if is_absent(&error) => return Ok(LeftoverOutcome::Gone),
            Err(error) => return Err(error),
        }
        if parent == git_common_folder {
            break;
        }
    }
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if is_absent(&error) => return Ok(LeftoverOutcome::Gone),
        Err(error) => return Err(error),
    };
    let file_type = metadata.file_type();
    if path == git_common_folder.join(TOP_COMMONDIR_NAME) && !file_type.is_dir() {
        std::fs::remove_file(path)?;
        return Ok(LeftoverOutcome::Removed);
    }
    if file_type.is_file() && metadata.len() == 0 && metadata.permissions().readonly() {
        std::fs::remove_file(path)?;
        return Ok(LeftoverOutcome::Removed);
    }
    if file_type.is_dir() {
        let marker = path.join(SANDBOX_MARKER_FOLDER_NAME);
        let mut names = std::fs::read_dir(path)?;
        if let Some(first) = names.next().transpose()? {
            if first.file_name() != SANDBOX_MARKER_FOLDER_NAME
                || names.next().transpose()?.is_some()
                || !is_empty_folder(&marker)?
            {
                return Ok(LeftoverOutcome::NotLeftover);
            }
            std::fs::remove_dir(&marker)?;
        }
        drop(names);
        std::fs::remove_dir(path)?;
        return Ok(LeftoverOutcome::Removed);
    }
    Ok(LeftoverOutcome::NotLeftover)
}

// Whether `error` says nothing is at a path: not found, or a parent on it is not a folder.
fn is_absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

// Whether `path` is a folder itself, not a link to one, that holds nothing.
fn is_empty_folder(path: &Path) -> io::Result<bool> {
    if !std::fs::symlink_metadata(path)?.file_type().is_dir() {
        return Ok(false);
    }
    Ok(std::fs::read_dir(path)?.next().is_none())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::{
        LeftoverOutcome, RecordedEntry, TOP_COMMONDIR_NAME, read_entry_facts, sweep_entry,
    };

    // The record of `name` under `git_folder` as a session's start took it.
    fn recorded(git_folder: &Path, name: &str) -> RecordedEntry {
        let path = git_folder.join(name);
        let facts_at_start = read_entry_facts(&path).expect("the start's read");
        RecordedEntry {
            path,
            facts_at_start,
        }
    }

    // Killed by a sweep that removes what existed at the start, a leftover's name holding the
    // person's content or an empty file anyone may write, or that keeps a planted `commondir`.
    #[test]
    fn only_a_leftover_absent_at_the_start_and_still_empty_is_removed() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let git_folder = scratch.path();
        fs::create_dir(git_folder.join("branches")).expect("the person's empty folder");
        let start = [
            "config.worktree",
            "remotes",
            "lfs",
            "glab-cli",
            "objects",
            "branches",
            TOP_COMMONDIR_NAME,
            "config.lock",
        ]
        .map(|name| recorded(git_folder, name));

        let placeholder = git_folder.join("config.worktree");
        fs::write(&placeholder, b"").expect("an empty placeholder");
        let mut placeholder_permissions = fs::metadata(&placeholder)
            .expect("the placeholder's facts")
            .permissions();
        placeholder_permissions.set_readonly(true);
        fs::set_permissions(&placeholder, placeholder_permissions)
            .expect("a read-only placeholder");
        fs::write(git_folder.join("config.lock"), b"").expect("git's own empty lock");
        fs::create_dir(git_folder.join("glab-cli")).expect("an empty stub");
        fs::create_dir_all(git_folder.join("lfs/.claude-sandbox-noreplace")).expect("a marker");
        fs::create_dir(git_folder.join("remotes")).expect("a stub the person filled");
        fs::write(git_folder.join("remotes/origin"), b"url").expect("the person's remote");
        fs::create_dir_all(git_folder.join("objects/.claude-sandbox-noreplace/x"))
            .expect("a marker holding content");
        fs::write(git_folder.join(TOP_COMMONDIR_NAME), b"/planted\n").expect("a planted file");

        let outcomes = start
            .iter()
            .map(|entry| sweep_entry(entry, git_folder).expect("the sweep reads and removes"))
            .collect::<Vec<_>>();

        assert_eq!(
            outcomes,
            [
                LeftoverOutcome::Removed,
                LeftoverOutcome::NotLeftover,
                LeftoverOutcome::Removed,
                LeftoverOutcome::Removed,
                LeftoverOutcome::NotLeftover,
                LeftoverOutcome::ExistedAtStart,
                LeftoverOutcome::Removed,
                LeftoverOutcome::NotLeftover,
            ]
        );
        assert!(git_folder.join("config.lock").exists());
        assert!(!git_folder.join("config.worktree").exists());
        assert!(!git_folder.join("lfs").exists());
        assert!(!git_folder.join("glab-cli").exists());
        assert!(git_folder.join("remotes/origin").exists());
        assert!(
            git_folder
                .join("objects/.claude-sandbox-noreplace/x")
                .exists()
        );
        assert!(git_folder.join("branches").is_dir());
        assert!(!git_folder.join(TOP_COMMONDIR_NAME).exists());
    }
}
