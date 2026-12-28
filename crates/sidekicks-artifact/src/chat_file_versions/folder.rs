//! Resolves a write against the managed mount that owns it, in the filesystem that reported it.

use std::path::{Component, Path, PathBuf};

use rusqlite::{OptionalExtension as _, Row, named_params};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_platforms::PathRules;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::{place_column, text_column};
use sidekicks_workspace::git::GIT_ENTRY_NAME;
use sidekicks_workspace::managed::write_watcher::ManagedWorkspaceWrite;
use sidekicks_workspace::wsl::distribution_place;

use super::{ChatFileVersions, WorkspacePath};
use crate::refusals::ArtifactError;

const FOLDER_MOUNT_SQL: &str = "SELECT id,managed_session_id,canonical_root,place
    FROM repo_mounts WHERE managed_session_id = @folderName
      AND EXISTS (SELECT 1 FROM current_managed_folders WHERE repo_mount_id = repo_mounts.id)";

const HELD_FOLDER_MOUNTS_SQL: &str =
    "SELECT mount.id,mount.managed_session_id,mount.canonical_root,mount.place
    FROM repo_mounts AS mount JOIN current_managed_folders AS hold ON hold.repo_mount_id = mount.id
    WHERE hold.session_id = @sessionId";

/// The managed mount behind a chat folder, including the id used to open it in its distribution.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct ChatFolder {
    pub(super) repo_mount_id: RepoMountId,
    pub(super) name: SessionId,
    pub(super) place: Option<Place>,
    pub(super) root: PathBuf,
}

impl ChatFolder {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            repo_mount_id: text_column(row, 0, |id| RepoMountId::new(&id))?,
            name: text_column(row, 1, |id| SessionId::new(&id))?,
            root: PathBuf::from(row.get::<_, String>(2)?),
            place: place_column(row, 3)?,
        })
    }

    fn relative_path(&self, path: &Path) -> Option<ComposedText> {
        relative_path(self.place.as_ref(), &self.root, path)
    }
}

/// The mount-relative spelling shared by live writes and transferred versions.
pub(crate) fn relative_path(
    place: Option<&Place>,
    root: &Path,
    path: &Path,
) -> Option<ComposedText> {
    if distribution_place(place).is_some() {
        // Linux treats a backslash as a filename character, even on a Windows connection.
        let relative = path
            .to_str()?
            .strip_prefix(root.to_str()?)?
            .strip_prefix('/')?;
        return managed_name(relative.to_owned());
    }
    native_path_name(path.strip_prefix(root).ok()?)
}

// Tool paths and watch paths use the same spelling as Markdown and the file pane.
// Check the native spelling before converting separators to avoid a lossy replacement.
fn native_path_name(relative: &Path) -> Option<ComposedText> {
    relative.to_str()?;
    if !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return None;
    }
    let name: PathBuf = relative.components().collect();
    managed_name(PathRules::NATIVE.posix_form(&name))
}

/// Validate both files and folder-only reports, including those received from a distribution.
pub(crate) fn managed_name(path: String) -> Option<ComposedText> {
    if path.contains('\0')
        || path.split('/').any(|part| {
            matches!(part, "" | "." | "..") || part.eq_ignore_ascii_case(GIT_ENTRY_NAME)
        })
    {
        return None;
    }
    ComposedText::new(path)
}

impl ChatFileVersions {
    /// Reads a watch report's folder, ignoring a stale report or one from another place.
    pub(super) async fn reported_path(
        &self,
        write: &ManagedWorkspaceWrite,
    ) -> Result<Option<WorkspacePath>, ArtifactError> {
        let path = if write.distribution.is_some() {
            // The guest already sent Linux names. A Windows host must keep backslashes.
            write
                .relative_path
                .to_str()
                .and_then(|name| managed_name(name.to_owned()))
        } else {
            native_path_name(&write.relative_path)
        };
        let Some(path) = path else {
            return Ok(None);
        };
        let session_id = write.session_id;
        let folder: Option<ChatFolder> = self
            .reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, ArtifactError>(
                    connection
                        .prepare_cached(FOLDER_MOUNT_SQL)?
                        .query_row(
                            named_params! {"@folderName":session_id.text().as_str()},
                            ChatFolder::read,
                        )
                        .optional()?,
                )
            })
            .await?;
        Ok(folder
            .filter(|folder| {
                distribution_place(folder.place.as_ref()) == write.distribution.as_ref()
            })
            .map(|folder| (folder, path)))
    }

    /// Resolves a tool's path only against the managed folders its session holds.
    pub(super) async fn workspace_path_of(
        &self,
        session_id: SessionId,
        path: &Path,
    ) -> Result<Option<WorkspacePath>, ArtifactError> {
        let path = path.to_owned();
        self.reads
            .read(ReadLength::Short, move |connection| {
                let mut query = connection.prepare_cached(HELD_FOLDER_MOUNTS_SQL)?;
                let folders = query.query_map(
                    named_params! {"@sessionId":session_id.text().as_str()},
                    ChatFolder::read,
                )?;
                for folder in folders {
                    let folder = folder?;
                    if let Some(relative) = folder.relative_path(&path) {
                        return Ok(Some((folder, relative)));
                    }
                }
                Ok(None)
            })
            .await
    }
}
