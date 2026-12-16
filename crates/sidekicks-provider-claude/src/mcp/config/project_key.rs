//! The key `.claude.json` files a project's entry under in its `projects` map, found as Claude Code
//! finds it: the root with every link resolved, then the root of the repository it sits in, the
//! main checkout's for a linked worktree.

use std::fs;
use std::path::{Path, PathBuf};

use sidekicks_platforms::{real_path, resolve_path_against};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_workspace::git::GIT_ENTRY_NAME;

use crate::session::settings_file::ClaudeSettingsReadError;

// The start of a linked worktree's `.git` file, before the path of its own git folder.
const GIT_FOLDER_LINE_PREFIX: &str = "gitdir:";
// The file in a worktree's git folder naming the repository's common git folder.
const COMMON_FOLDER_FILE: &str = "commondir";
// The file in a worktree's git folder naming the worktree's `.git` file back.
const WORKTREE_LINK_FILE: &str = "gitdir";
// The folder of the common git folder holding each linked worktree's git folder.
const WORKTREES_FOLDER: &str = "worktrees";

/// The key `.claude.json` files the project rooted at `root` under: the root with every link
/// resolved, the names below its deepest existing folder kept as written, then the nearest folder
/// at or above it holding a `.git` entry, which for a linked worktree whose git folder names it
/// back is the main checkout's root. Fails as the resolve does, or when the walk gives no answer
/// within the bounded read's ceiling.
pub(crate) async fn resolve_claude_config_project_key(
    root: &str,
) -> Result<String, ClaudeSettingsReadError> {
    let root = Path::new(root);
    let failed = |failure| ClaudeSettingsReadError {
        path: root.to_path_buf(),
        failure,
    };
    let resolved = resolve_real_location(root).await.map_err(failed)?;
    let key = read_within_ceiling(&resolved, |folder| Ok(find_project_folder(folder)))
        .await
        .map_err(failed)?;
    Ok(sidekicks_platforms::wsl::process_path(&key))
}

// The folder Claude Code files `folder`'s project under: the root of the repository it sits in,
// the main checkout's for a linked worktree, else `folder` itself. A `.git` entry that cannot be
// read is passed over, as Claude Code passes it over.
fn find_project_folder(folder: &Path) -> PathBuf {
    let Some(repository_root) = folder.ancestors().find(|ancestor| {
        fs::metadata(ancestor.join(GIT_ENTRY_NAME))
            .is_ok_and(|entry| entry.is_dir() || entry.is_file())
    }) else {
        return folder.to_path_buf();
    };
    find_main_checkout(repository_root).unwrap_or_else(|| repository_root.to_path_buf())
}

// The main checkout of the linked worktree rooted at `worktree_root`: the worktree's `.git` file
// names its git folder, whose `commondir` names the repository's common git folder, which must
// hold it under `worktrees/`, and whose `gitdir` names the worktree's `.git` file back. Each path
// is joined and folded as written, as Claude Code joins it, except the back-link, which is resolved
// through its links before it is compared. `None` where any of them is missing or
// does not agree, as for a checkout of its own or a submodule. The main checkout is the common
// folder's parent where the common folder is a `.git` folder, else the common folder itself.
fn find_main_checkout(worktree_root: &Path) -> Option<PathBuf> {
    let git_path = |base: &Path, path: &str| {
        if path.starts_with('/')
            && let Some(mut location) = sidekicks_platforms::distribution_of(worktree_root)
        {
            location.linux_path = path.to_owned();
            return Some(location.windows_path());
        }
        resolve_path_against(base.to_str()?, path)
            .ok()
            .map(PathBuf::from)
    };
    let read_line = |file: &Path| Some(fs::read_to_string(file).ok()?.trim().to_owned());
    let git_line = read_line(&worktree_root.join(GIT_ENTRY_NAME))?;
    let git_folder = git_path(
        worktree_root,
        git_line.strip_prefix(GIT_FOLDER_LINE_PREFIX)?.trim(),
    )?;
    let common_line = read_line(&git_folder.join(COMMON_FOLDER_FILE))?;
    let common_folder = git_path(&git_folder, &common_line)?;
    if git_folder.parent()? != common_folder.join(WORKTREES_FOLDER) {
        return None;
    }
    let link_line = read_line(&git_folder.join(WORKTREE_LINK_FILE))?;
    let linked_back = git_path(&git_folder, &link_line)?;
    if real_path(Path::new(&linked_back)).ok()? != worktree_root.join(GIT_ENTRY_NAME) {
        return None;
    }
    if common_folder.file_name()? == GIT_ENTRY_NAME {
        common_folder.parent().map(Path::to_path_buf)
    } else {
        Some(common_folder)
    }
}
