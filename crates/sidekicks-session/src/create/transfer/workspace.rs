//! Project histories land in a new tree when files were selected. A chat keeps its files
//! in a managed mount. Neither path accepts a target directory from the sender.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::session::transfer::{SessionTransferMode, SessionTransferPlan};
use sidekicks_platforms::file_facts_of;
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::session_place::read_session_place;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_workspace::git::process::GIT_OUTPUT_MAX_BYTES;
use sidekicks_workspace::git::transfer::{self, PreparedWorkspace, WorkspacePayload};
use sidekicks_workspace::repo::mount::service::new_repo_mount_id;
use sidekicks_workspace::working_folder::SessionWorkingFolder;
use tokio_util::sync::CancellationToken;

use super::{SessionCreateError, SessionForks, TransferError, changed, files};

// A partial delivery can already contain an incomplete inventory. Only the receiver
// records this marker, after verification and before the first workspace reservation.
const PREPARING: &str = "preparing-workspace";

// Preserve the exact private installation receipts independently of the payload
// generation. A peer may supply neither a checkpoint nor any of its filenames.
type Checkpoint = BTreeMap<String, String>;

// A missing file can be recreated from local evidence. Refuse any divergence
// or change of identity, including while reading the inventory or index.
fn checkpoint_file(
    root: &StoredTree,
    name: &str,
    saved: Option<&[u8]>,
) -> Result<Option<Vec<u8>>, TransferError> {
    let open = || {
        root.held()?
            .open_isolated_file(root.path(), Path::new(name))
    };
    let (file, facts) = match open()? {
        Some(existing) => existing,
        None => {
            let Some(bytes) = saved else { return Ok(None) };
            if bytes.len() > GIT_OUTPUT_MAX_BYTES {
                return Err(files::too_large());
            }
            files::write_transfer_file(root, name, |output| {
                output.write_all(bytes)?;
                Ok(())
            })?;
            open()?.ok_or_else(changed)?
        }
    };
    if facts.size > GIT_OUTPUT_MAX_BYTES as u64 {
        return Err(files::too_large());
    }
    let mut bytes = Vec::with_capacity(facts.size as usize);
    (&file).take(facts.size).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != facts.size
        || saved.is_some_and(|expected| expected != bytes.as_slice())
        || file_facts_of(&file)? != facts
        || open()?.is_none_or(|(_, current)| current != facts)
    {
        return Err(changed());
    }
    Ok(Some(bytes))
}

fn checkpoint(root: &StoredTree, saved: Option<&Checkpoint>) -> Result<Checkpoint, TransferError> {
    let mut current = Checkpoint::new();
    for name in [
        PREPARING,
        transfer::WORKSPACE_RECEIPT,
        transfer::LFS_RECEIPT,
    ] {
        let expected = saved
            .and_then(|records| records.get(name))
            .map(String::as_bytes);
        if let Some(bytes) = checkpoint_file(root, name, expected)? {
            current.insert(
                name.to_owned(),
                String::from_utf8(bytes).map_err(io::Error::other)?,
            );
        }
    }
    root.verify()?;
    if saved.is_some_and(|expected| *expected != current) {
        return Err(changed());
    }
    Ok(current)
}

struct RollbackFiles {
    inventory: Vec<u8>,
    index: Option<Vec<u8>>,
}

impl RollbackFiles {
    fn read(root: &StoredTree) -> Result<Self, TransferError> {
        let workspace = root.descendant(&root.path().join("workspace"))?;
        Ok(Self {
            inventory: checkpoint_file(&workspace, transfer::INVENTORY, None)?
                .ok_or_else(changed)?,
            index: checkpoint_file(&workspace, transfer::INDEX, None)?,
        })
    }

    fn restore(self, root: &StoredTree) -> Result<(), TransferError> {
        let workspace = root.descendant(&root.path().join("workspace"))?;
        let workspace = if workspace.is_present() {
            workspace
        } else {
            root.create_private_child("workspace".as_ref())?
        };
        checkpoint_file(&workspace, transfer::INVENTORY, Some(&self.inventory))?
            .ok_or_else(changed)?;
        let current = checkpoint_file(&workspace, transfer::INDEX, self.index.as_deref())?;
        if current.is_some() != self.index.is_some() {
            return Err(changed());
        }
        workspace.flush_ancestry()?;
        Ok(())
    }
}

impl SessionForks {
    pub(super) async fn restore_checkpoint(
        &self,
        root: &StoredTree,
        plan: &SessionTransferPlan,
    ) -> Result<bool, TransferError> {
        let id = plan.transfer_id;
        let saved: Option<String> = self
            .creation
            .reads
            .read(ReadLength::Long, move |db| {
                Ok::<_, TransferError>(db.query_row(
                    "SELECT (SELECT workspace_receipt FROM session_transfer_blocks
                     WHERE transfer_id=? AND number=0)",
                    [id.to_string()],
                    |row| row.get(0),
                )?)
            })
            .await?;
        let Some(saved) = saved else { return Ok(false) };
        let owner = root.clone();
        tokio::task::spawn_blocking(move || {
            checkpoint(&owner, Some(&serde_json::from_str(&saved)?))?;
            Ok(true)
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(super) async fn save_checkpoint(
        &self,
        root: &StoredTree,
        plan: &SessionTransferPlan,
        checkout: bool,
    ) -> Result<(), TransferError> {
        let owner = root.clone();
        let files_selected = plan.project_id.is_none() || plan.files.is_some();
        let (encoded, inventory, index) = tokio::task::spawn_blocking(move || {
            let records = checkpoint(&owner, None)?;
            if records.contains_key(PREPARING) != files_selected
                || records.contains_key(transfer::WORKSPACE_RECEIPT) != files_selected
                || (!files_selected && !records.is_empty())
            {
                return Err(changed());
            }
            let (inventory, index) = if files_selected {
                let files = RollbackFiles::read(&owner)?;
                if files.index.is_some() != checkout {
                    return Err(changed());
                }
                (Some(files.inventory), files.index)
            } else {
                (None, None)
            };
            Ok::<_, TransferError>((serde_json::to_string(&records)?, inventory, index))
        })
        .await
        .map_err(io::Error::other)??;
        self.creation
            .writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE session_transfer_blocks SET workspace_receipt=?1,
                     workspace_inventory=?2, workspace_index=?3
                 WHERE transfer_id=?4 AND number=0 AND workspace_receipt IS NULL
                   AND EXISTS (SELECT 1 FROM session_transfers WHERE id=?4
                       AND incoming=1 AND phase IN ('sending','checking'))",
                ),
                bindings: StatementBindings::Positional(vec![
                    encoded.into(),
                    inventory.into(),
                    index.into(),
                    plan.transfer_id.to_string().into(),
                ]),
                expected_row_count: Some(1),
            }])
            .await
            .map_err(SessionCreateError::from)?;
        Ok(())
    }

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
        let prepare = || {
            let selected = root.descendant(&root.path().join("workspace"))?;
            selected.held()?;
            Ok::<_, TransferError>(WorkspacePayload::new(selected, cancel))
        };
        if let (Some(project), Some(mount)) = (plan.project_id, plan.repo_mount_id) {
            let selected = self
                .creation
                .read_session_mount(session, Some(project))
                .await?
                .filter(|selected| selected.id == mount)
                .ok_or_else(changed)?;
            let workspace = if plan.files.is_some() {
                let payload = prepare()?;
                files::mark(root, PREPARING, session).await?;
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
        let payload = prepare()?;
        let chat = self
            .transferred_chat(root, plan, session, &payload, false)
            .await?;
        Ok((
            chat.repo_mount_id,
            PreparedWorkspace {
                folder: chat.path,
                place: chat.place,
                tree: None,
            },
        ))
    }

    async fn transferred_chat(
        &self,
        root: &StoredTree,
        plan: &SessionTransferPlan,
        session: SessionId,
        payload: &WorkspacePayload,
        abort: bool,
    ) -> Result<sidekicks_workspace::managed::service::ManagedWorkspace, TransferError> {
        let root = root.clone();
        let mount = tokio::task::spawn_blocking(move || {
            match files::read::<RepoMountId>(&root, PREPARING) {
                Err(TransferError::File(error))
                    if error.kind() == io::ErrorKind::NotFound && !abort =>
                {
                    let mount = new_repo_mount_id();
                    files::write(&root, PREPARING, &mount)?;
                    Ok(mount)
                }
                result => result,
            }
        })
        .await
        .map_err(io::Error::other)??;
        Ok(self
            .creation
            .managed_workspaces
            .transfer(session, mount, plan.chat_place.as_ref(), payload, abort)
            .await?)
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
        let verified = self.restore_checkpoint(root, plan).await?;
        if !files::marked(root, PREPARING).await? {
            if (verified && (plan.project_id.is_none() || plan.files.is_some()))
                || files::marked(root, transfer::WORKSPACE_RECEIPT).await?
            {
                return Err(changed());
            }
            return Ok(());
        }
        if verified {
            // A completed preparation requires no source payload for rollback.
            // Reconstruct just the saved listing and inventory, never working files.
            let id = plan.transfer_id;
            let owner = root.clone();
            self.creation
                .reads
                .read(ReadLength::Long, move |db| {
                    let files = db.query_row(
                        "SELECT workspace_inventory, workspace_index FROM session_transfer_blocks
                     WHERE transfer_id=? AND number=0 AND workspace_receipt IS NOT NULL",
                        [id.to_string()],
                        |row| {
                            Ok(RollbackFiles {
                                inventory: row.get(0)?,
                                index: row.get(1)?,
                            })
                        },
                    )?;
                    files.restore(&owner)
                })
                .await?;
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
        } else {
            self.transferred_chat(root, plan, session, &payload, true)
                .await?;
        }
        Ok(())
    }
}
