//! Resolves a write against the managed mount that owns it, in the filesystem that reported it.

use std::path::{Component, Path, PathBuf};

use rusqlite::{OptionalExtension as _, Row, named_params};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::{place_column, text_column};
use sidekicks_workspace::managed::write_watcher::ManagedWorkspaceWrite;
use sidekicks_workspace::wsl::distribution_place;

use super::{ChatFileVersions, WorkspacePath};
use crate::refusals::ArtifactError;

const FOLDER_MOUNT_SQL: &str = "SELECT id,managed_session_id,canonical_root,place
    FROM repo_mounts WHERE managed_session_id = @folderName";

const HELD_FOLDER_MOUNTS_SQL: &str =
    "SELECT mount.id,mount.managed_session_id,mount.canonical_root,mount.place
    FROM repo_mounts AS mount JOIN managed_folder_holds AS hold ON hold.repo_mount_id = mount.id
    WHERE hold.session_id = @sessionId";

/// The managed mount behind a chat folder, including the id used to open it in its distribution.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct ChatFolder {
    pub(super) repo_mount_id: RepoMountId,
    pub(super) name: SessionId,
    pub(super) distribution: Option<WslPlace>,
    pub(super) root: PathBuf,
}

impl ChatFolder {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            repo_mount_id: text_column(row, 0, |id| RepoMountId::new(&id))?,
            name: text_column(row, 1, |id| SessionId::new(&id))?,
            root: PathBuf::from(row.get::<_, String>(2)?),
            distribution: distribution_place(place_column(row, 3)?.as_ref()).cloned(),
        })
    }

    fn relative_path(&self, path: &Path) -> Option<ComposedText> {
        if self.distribution.is_some() {
            // Linux treats a backslash as a filename character, even on a Windows connection.
            let relative = path
                .to_str()?
                .strip_prefix(self.root.to_str()?)?
                .strip_prefix('/')?;
            if relative
                .split('/')
                .any(|name| matches!(name, "" | "." | ".."))
            {
                return None;
            }
            return ComposedText::new(relative.to_owned());
        }
        let relative = path.strip_prefix(&self.root).ok()?;
        if !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return None;
        }
        ComposedText::new(relative.to_string_lossy().into_owned())
    }
}

impl ChatFileVersions {
    /// Reads a watch report's folder, ignoring a stale report or one from another place.
    pub(super) async fn reported_path(
        &self,
        write: &ManagedWorkspaceWrite,
    ) -> Result<Option<WorkspacePath>, ArtifactError> {
        let Some(path) = ComposedText::new(write.relative_path.to_string_lossy().into_owned())
        else {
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
            .filter(|folder| folder.distribution == write.distribution)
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
