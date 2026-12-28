//! Project histories land in a new tree when files were selected. A chat keeps its files
//! in a managed mount. Neither path accepts a target directory from the sender.

use std::path::PathBuf;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::session::transfer::{SessionTransferMode, SessionTransferPlan};
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::session_place::read_session_place;
use sidekicks_workspace::git::transfer::{self, PreparedWorkspace, WorkspacePayload};
use sidekicks_workspace::working_folder::SessionWorkingFolder;
use tokio_util::sync::CancellationToken;

use super::{SessionCreateError, SessionForks, TransferError, changed, files};

// A partial delivery can already contain an incomplete inventory. Only the receiver
// records this marker, after verification and before the first workspace reservation.
const PREPARING: &str = "preparing-workspace";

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
        root: &StoredTree,
        plan: &SessionTransferPlan,
        folder: &SessionWorkingFolder,
        cancel: &CancellationToken,
    ) -> Result<(Vec<PathBuf>, Option<Sha256Hex>), TransferError> {
        if plan.files.is_none() && folder.shape == SessionShape::Project {
            return Ok((Vec::new(), None));
        }
        super::check_cancel(cancel)?;
        self.verify_checkout(folder, plan).await?;
        let payload = files::private_folder(root, "workspace").await?;
        let digest = transfer::capture(
            &self.git,
            folder,
            plan.files.as_ref(),
            plan.destination_head.as_ref(),
            &WorkspacePayload::new(payload.clone(), cancel),
        )
        .await?;
        payload.verify()?;
        let mut entries = tokio::fs::read_dir(payload.path()).await?;
        let mut paths = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            if !entry.file_type().await?.is_file() {
                return Err(changed());
            }
            paths.push(entry.path());
        }
        payload.verify()?;
        paths.sort();
        Ok((paths, Some(digest)))
    }

    async fn verify_checkout(
        &self,
        folder: &SessionWorkingFolder,
        plan: &SessionTransferPlan,
    ) -> Result<(), TransferError> {
        if folder.shape == SessionShape::Project {
            let identity =
                transfer::checkout_identity(&self.git, &self.creation.reads, folder).await?;
            if plan.source_checkout.as_ref() != Some(&identity) {
                return Err(changed());
            }
        } else if plan.project_id.is_some() || plan.files.is_some() {
            return Err(changed());
        }
        Ok(())
    }

    pub(super) async fn verify_workspace(
        &self,
        folder: &SessionWorkingFolder,
        revision: &Sha256Hex,
        plan: &SessionTransferPlan,
        cancel: &CancellationToken,
    ) -> Result<(), TransferError> {
        super::check_cancel(cancel)?;
        self.verify_checkout(folder, plan).await?;
        let current = transfer::fingerprint(&self.git, folder, plan.files.as_ref(), cancel).await?;
        if current != *revision {
            return Err(changed());
        }
        self.verify_checkout(folder, plan).await
    }

    pub(super) async fn destination_workspace(
        &self,
        root: &StoredTree,
        plan: &SessionTransferPlan,
        session: SessionId,
        cancel: &CancellationToken,
    ) -> Result<(RepoMountId, PreparedWorkspace), TransferError> {
        super::check_cancel(cancel)?;
        root.verify()?;
        let existing = self
            .creation
            .read_session_mount(session, plan.project_id)
            .await?;
        let prepare = async || {
            let selected = root.descendant(&root.path().join("workspace"))?;
            selected.held()?;
            files::mark(root, PREPARING, session).await?;
            Ok::<_, TransferError>(WorkspacePayload::new(selected, cancel))
        };
        if let (Some(project), Some(mount)) = (plan.project_id, plan.repo_mount_id) {
            let selected = existing
                .filter(|selected| selected.id == mount)
                .ok_or_else(changed)?;
            let workspace = if plan.files.is_some() {
                let payload = prepare().await?;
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
        let payload = prepare().await?;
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
        let folder = transfer::folder_files(
            &self.git,
            place.as_ref(),
            &payload,
            &folder,
            plan.transfer_id,
            false,
        )
        .await?;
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
        root: &StoredTree,
        plan: &SessionTransferPlan,
        session: SessionId,
    ) -> Result<(), TransferError> {
        if !plan.matches_destination(session) {
            return Err(changed());
        }
        if !files::marked(root, PREPARING).await? {
            return Ok(());
        }
        let payload = WorkspacePayload::new(
            root.descendant(&root.path().join("workspace"))?,
            &CancellationToken::new(),
        );
        if let (Some(project), Some(mount)) = (plan.project_id, plan.repo_mount_id) {
            if plan.files.is_some() {
                self.creator
                    .abort_transfer(session, project, mount, &payload, plan.transfer_id)
                    .await?;
            }
        } else if let Some(chat) = self.creation.read_session_mount(session, None).await? {
            transfer::folder_files(
                &self.git,
                chat.place.as_ref(),
                &payload,
                &chat.root,
                plan.transfer_id,
                true,
            )
            .await?;
        }
        Ok(())
    }
}
