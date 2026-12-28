//! Project histories land in a new tree when files were selected. A chat keeps its files
//! in a managed mount. Neither path accepts a target directory from the sender.

use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::mount::{RepoMountId, VcsType};
use sidekicks_contracts::repo::transfer::WorkspaceTransferSelection;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::session::transfer::{SessionTransferMode, SessionTransferPlan};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::session_place::read_session_place;
use sidekicks_workspace::git::transfer::{self, PreparedWorkspace};
use sidekicks_workspace::working_folder::SessionWorkingFolder;

use super::{SessionCreateError, SessionForks, TransferError, changed, files};

// A partial delivery can already contain an incomplete inventory. Only the receiver
// records this marker, after verification and before the first workspace reservation.
const PREPARING: &str = "preparing-workspace";

fn source(folder: &SessionWorkingFolder) -> Result<(&Path, bool), TransferError> {
    let repository = folder.repository.as_ref().ok_or_else(changed)?;
    let git = folder.shape == SessionShape::Project && repository.vcs_type == VcsType::Git;
    let path = if git {
        repository.checkout()
    } else {
        folder.working_folder.as_deref().ok_or_else(changed)?
    };
    Ok((path, git))
}

impl SessionForks {
    /// A returning chat keeps its place. A new chat uses the installed provider's preference.
    /// A failed lookup leaves the choice unconfirmed.
    pub async fn transfer_chat_place(
        &self,
        session: SessionId,
        mode: SessionTransferMode,
        provider: &ProviderId,
    ) -> Result<Option<Place>, TransferError> {
        if mode == SessionTransferMode::Move
            && let Some(place) = self
                .creation
                .reads
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, TransferError>(read_session_place(reader, &session)?)
                })
                .await?
        {
            return Ok(Some(place));
        }
        Ok(self.creation.chat_place(provider).await?)
    }

    pub(super) async fn capture_workspace(
        &self,
        root: &Path,
        plan: &SessionTransferPlan,
        folder: &SessionWorkingFolder,
    ) -> Result<(Vec<PathBuf>, Option<Sha256Hex>), TransferError> {
        if plan.files.is_none() && folder.shape == SessionShape::Project {
            return Ok((Vec::new(), None));
        }
        let (path, git) = source(folder)?;
        let place = folder.place.as_ref();
        let chat;
        let selection = if let Some(files) = &plan.files {
            files
        } else {
            let preview = transfer::preview(&self.git, place, path, git).await?;
            chat = WorkspaceTransferSelection {
                revision: preview.revision,
                files: preview
                    .files
                    .into_iter()
                    .filter(|file| !file.ignored)
                    .map(|file| file.path)
                    .collect(),
            };
            &chat
        };
        let payload = files::private_folder(root.join("workspace")).await?;
        transfer::capture(
            &self.git,
            place,
            path,
            git,
            selection,
            plan.destination_head.as_ref(),
            &payload,
        )
        .await?;
        let mut entries = tokio::fs::read_dir(&payload).await?;
        let mut paths = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            if !entry.file_type().await?.is_file() {
                return Err(changed());
            }
            paths.push(entry.path());
        }
        paths.sort();
        Ok((paths, Some(selection.revision.clone())))
    }

    pub(super) async fn verify_workspace(
        &self,
        folder: &SessionWorkingFolder,
        revision: &Sha256Hex,
    ) -> Result<(), TransferError> {
        let (path, git) = source(folder)?;
        let preview = transfer::preview(&self.git, folder.place.as_ref(), path, git).await?;
        if preview.revision != *revision {
            return Err(changed());
        }
        Ok(())
    }

    pub(super) async fn destination_workspace(
        &self,
        root: &Path,
        plan: &SessionTransferPlan,
        session: SessionId,
    ) -> Result<(RepoMountId, PreparedWorkspace), TransferError> {
        let payload = root.join("workspace");
        let existing = self
            .creation
            .read_session_mount(session, plan.project_id)
            .await?;
        if plan.project_id.is_none() || plan.files.is_some() {
            let marker = root.join(PREPARING);
            if !tokio::fs::try_exists(&marker).await? {
                tokio::task::spawn_blocking(move || files::write(&marker, &session))
                    .await
                    .map_err(std::io::Error::other)??;
            }
        }
        if let (Some(project), Some(mount)) = (plan.project_id, plan.repo_mount_id) {
            let selected = existing
                .filter(|selected| selected.id == mount)
                .ok_or_else(changed)?;
            let workspace = if plan.files.is_some() {
                self.creator
                    .prepare_transfer(session, project, mount, &payload, plan.transfer_id)
                    .await?
            } else {
                let folder = self
                    .creation
                    .workspaces
                    .check_binding(mount, None)
                    .await
                    .map_err(SessionCreateError::from)?;
                PreparedWorkspace {
                    folder,
                    place: selected.place,
                    tree: None,
                }
            };
            return Ok((mount, workspace));
        }
        let (mount, folder, place) = if let Some(chat) = existing {
            (chat.id, chat.root, chat.place)
        } else {
            let chat = self
                .creation
                .managed_workspaces
                .create(session, plan.chat_place.as_ref())
                .await
                .map_err(SessionCreateError::from)?;
            (chat.repo_mount_id, chat.path, chat.place)
        };
        if place != plan.chat_place {
            return Err(changed());
        }
        transfer::prepare_chat(&self.git, place.as_ref(), &payload, &folder).await?;
        Ok((
            mount,
            PreparedWorkspace {
                folder,
                place,
                tree: None,
            },
        ))
    }

    /// Roll back only the working files installed by the still-uncommitted operation.
    pub async fn abort_transfer(
        &self,
        root: &Path,
        plan: &SessionTransferPlan,
        session: SessionId,
    ) -> Result<(), TransferError> {
        if !plan.matches_destination(session) {
            return Err(changed());
        }
        if !tokio::fs::try_exists(root.join(PREPARING)).await? {
            return Ok(());
        }
        let payload = root.join("workspace");
        if let (Some(project), Some(mount)) = (plan.project_id, plan.repo_mount_id) {
            if plan.files.is_some() {
                self.creator
                    .abort_transfer(session, project, mount, &payload, plan.transfer_id)
                    .await?;
            }
        } else if let Some(chat) = self.creation.read_session_mount(session, None).await? {
            transfer::abort_chat(&self.git, chat.place.as_ref(), &payload, &chat.root).await?;
        }
        Ok(())
    }
}
