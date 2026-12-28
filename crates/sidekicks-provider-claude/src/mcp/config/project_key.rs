//! The key Claude Code uses in its projects map. Keep the original filesystem through
//! link resolution and the worktree walk, before spelling the result for the provider.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use sidekicks_platforms::wsl::process_path;
use sidekicks_platforms::{distribution_of, resolve_path_against};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::file::real_location::real_location;
use sidekicks_workspace::git::GIT_ENTRY_NAME;
use sidekicks_workspace::git::worktree::reads::{
    LINKED_RECORDS_FOLDER_NAME, RECORD_COMMONDIR_FILE_NAME, RECORD_GITDIR_FILE_NAME,
    read_pointer_here,
};

use crate::session::settings_file::ClaudeSettingsReadError;

const GIT_FOLDER_LINE_PREFIX: &str = "gitdir:";

/// Resolve the nearest repository, using the main checkout for a linked worktree.
/// An absent suffix keeps its spelling. Refuse a change of distribution or an
/// unreadable worktree pointer instead of consulting another profile's project.
pub(super) async fn resolve_claude_config_project_key(
    root: &str,
) -> Result<String, ClaudeSettingsReadError> {
    let root = Path::new(root);
    read_within_ceiling(root, project_key_on_disk)
        .await
        .map_err(|failure| ClaudeSettingsReadError {
            path: root.to_owned(),
            failure,
        })
}

/// Resolve from the original working path on the blocking thread that owns the file.
pub(super) fn project_key_on_disk(root: &Path) -> io::Result<String> {
    let folder = resolve_on_disk(root, root)?;
    for ancestor in folder.ancestors() {
        let git = ancestor.join(GIT_ENTRY_NAME);
        let Ok(entry) = fs::symlink_metadata(&git) else {
            continue;
        };
        if entry.is_dir() {
            return Ok(process_path(ancestor));
        }
        if entry.is_symlink() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if entry.is_file() {
            let main = find_main_checkout(ancestor)?;
            return Ok(process_path(main.as_deref().unwrap_or(ancestor)));
        }
    }
    Ok(process_path(&folder))
}

/// Resolve on a blocking worker, failing if a link crosses into or out of a distribution.
pub(super) fn resolve_on_disk(original: &Path, path: &Path) -> io::Result<PathBuf> {
    let owner = distribution_of(original);
    let check = |path: &Path| match (&owner, distribution_of(path)) {
        (None, None) => Ok(()),
        (Some(owner), Some(place)) if owner.distro.eq_ignore_ascii_case(&place.distro) => Ok(()),
        _ => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
    };
    check(path)?;
    let resolved = real_location(path)?;
    check(&resolved)?;
    resolved.to_str().ok_or(io::ErrorKind::InvalidData)?;
    Ok(resolved)
}

// A pointer must remain on this disk before we open any files below it. Resolve
// relative names as Claude Code does, including guest absolute names in an inventory.
fn git_path(base: &Path, path: &str) -> io::Result<PathBuf> {
    let path = if path.starts_with('/')
        && let Some(mut place) = distribution_of(base)
    {
        path.clone_into(&mut place.linux_path);
        place.windows_path()
    } else {
        let base = base.to_str().ok_or(io::ErrorKind::InvalidData)?;
        PathBuf::from(resolve_path_against(base, path)?)
    };
    resolve_on_disk(base, &path)
}

fn read_line(path: &Path) -> io::Result<Option<String>> {
    read_pointer_here(path)?
        .map(|bytes| {
            String::from_utf8(bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.utf8_error()))
        })
        .transpose()
}

// Only use a common folder whose record under worktrees names this .git file back.
fn find_main_checkout(root: &Path) -> io::Result<Option<PathBuf>> {
    let git = root.join(GIT_ENTRY_NAME);
    let line = read_line(&git)?;
    let Some(record) = line
        .as_deref()
        .and_then(|s| s.trim().strip_prefix(GIT_FOLDER_LINE_PREFIX))
    else {
        return Ok(None);
    };
    let record = git_path(root, record.trim())?;
    let Some(common) = read_line(&record.join(RECORD_COMMONDIR_FILE_NAME))? else {
        return Ok(None);
    };
    let common = git_path(&record, common.trim())?;
    if record.parent() != Some(common.join(LINKED_RECORDS_FOLDER_NAME).as_path()) {
        return Ok(None);
    }
    let Some(link) = read_line(&record.join(RECORD_GITDIR_FILE_NAME))? else {
        return Ok(None);
    };
    if git_path(&record, link.trim())? != git {
        return Ok(None);
    }
    Ok(
        if common
            .file_name()
            .is_some_and(|name| name == GIT_ENTRY_NAME)
        {
            common.parent().map(Path::to_path_buf)
        } else {
            Some(common)
        },
    )
}
