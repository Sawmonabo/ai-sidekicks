//! Private operation folders. No peer can name a local receipt, a prepared provider
//! file, a repository root, or another operation's staging tree.

use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use sidekicks_artifact::admission::transfer_space;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::transfer::{SessionTransferId, SessionTransferPhase as Phase};
use sidekicks_contracts::wire::id::{UuidTextForm, mint_uuid_v7};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::HeldFolder;
use sidekicks_provider::driver::import::transfer::MAX_NATIVE_FILES;
use sidekicks_store::data_folder::TRANSFERS_FOLDER_NAME;
use sidekicks_store::data_folder::removal::{RunFolderIdentity, StoredTree};
use sidekicks_store::database::statement::WriteStatement;

use super::store::{Operation, statement};
use super::{SessionTransfers, blocks, changed, internal};

/// Local attempt and original directory lineage. A crash before the database accepts an
/// attempt can leave only an empty folder. A retry never adopts it or removes an unknown tree.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TransferStorage {
    generation: UuidTextForm,
    identity: RunFolderIdentity,
    pub(super) retired: bool,
}

fn attempt(data: &Path, id: SessionTransferId, generation: UuidTextForm) -> PathBuf {
    data.join(TRANSFERS_FOLDER_NAME)
        .join(format!("{id}-{}", generation.text().as_str()))
}

pub(super) fn allowed(path: &Path) -> bool {
    let mut parts = path.components();
    let Some(Component::Normal(first)) = parts.next() else {
        return false;
    };
    let Some(first) = first.to_str() else {
        return false;
    };
    let Some(second) = parts.next() else {
        return matches!(first, "session" | "history") && path.as_os_str() == first;
    };
    let Component::Normal(name) = second else {
        return false;
    };
    let Some(name) = name.to_str() else {
        return false;
    };
    if parts.next().is_some() || path.as_os_str() != Path::new(first).join(name).as_os_str() {
        return false;
    }
    match first {
        "native" => name.strip_prefix("native-").is_some_and(|number| {
            number
                .parse::<usize>()
                .is_ok_and(|index| index < MAX_NATIVE_FILES && index.to_string() == number)
        }),
        "workspace" => {
            matches!(name, "inventory" | "index" | "history.pack")
                || Sha256Hex::new(name.to_owned()).is_some()
        }
        "attachments" => name == "inventory" || Sha256Hex::new(name.to_owned()).is_some(),
        _ => false,
    }
}

pub(super) enum Allocation {
    Capture,
    Receive {
        pages: u64,
        guard: WriteStatement,
        final_page: WriteStatement,
    },
    Recover(StoredTree),
    Rollback(StoredTree),
}

impl SessionTransfers {
    // Hold the shared ledger until the entire reservation, including any inventory
    // and destination guard, commits. A refused allocation never leaves an occupied slot.
    pub(super) async fn allocate(
        &self,
        op: &mut Operation,
        allocation: Allocation,
        ready: impl FnOnce() -> Result<(), HandlerError>,
    ) -> Result<StoredTree, HandlerError> {
        let id = op.plan.transfer_id;
        let previous = op
            .storage
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(internal)?;
        let mut writes = Vec::new();
        let mut absence = None;
        let rollback = matches!(&allocation, Allocation::Rollback(_));
        let bytes = match allocation {
            Allocation::Capture if !op.incoming && previous.is_none() => transfer_space(0, 0, 0),
            Allocation::Receive {
                pages,
                guard,
                final_page,
            } if op.incoming && previous.is_none() => {
                writes.extend([guard, op.insert()?, final_page]);
                transfer_space(op.total.get(), 0, pages)
            }
            Allocation::Recover(missing)
                if op.incoming && previous.is_some() && !missing.is_present() =>
            {
                absence = Some(missing);
                // The durable reservation still includes publication, inventory and missing
                // bytes. Only the previously verified bytes need to be reclaimed.
                let mut reset = statement(
                    "UPDATE session_transfer_blocks SET verified=0,verified_bytes=0
                 WHERE transfer_id=?",
                    vec![id.to_string().into()],
                );
                reset.expected_row_count = None;
                writes.push(reset);
                self.read(move |db| {
                    Ok(db.query_row(
                        "SELECT verified FROM session_transfers WHERE id=? AND incoming=1",
                        [id.to_string()],
                        |row| row.get::<_, u64>(0),
                    )?)
                })
                .await?
            }
            Allocation::Rollback(missing)
                if op.incoming
                    && previous.is_some()
                    && !missing.is_present()
                    && matches!(op.phase, Phase::Canceled | Phase::Failed) =>
            {
                absence = Some(missing);
                transfer_space(0, 0, 0)
            }
            Allocation::Capture
            | Allocation::Receive { .. }
            | Allocation::Recover(_)
            | Allocation::Rollback(_) => {
                return Err(changed());
            }
        };
        let _reservation = self
            .admission
            .reserve_transfer(bytes)
            .await
            .map_err(internal)?;
        let folder = self.data_folder.clone();
        // A single parent entry can be lost for many operations. Preserve that proof
        // for every existing generation before any sibling recreates the parent.
        // The admission ledger serializes this check with all run allocations.
        let owner = folder.clone();
        let parent = tokio::task::spawn_blocking(move || {
            owner.select(&owner.path().join(TRANSFERS_FOLDER_NAME))
        })
        .await
        .map_err(internal)?
        .map_err(internal)?;
        if !parent.is_present() {
            let mut record = statement(
                "UPDATE session_transfers SET lost_generation=json_extract(storage,'$.generation')
                 WHERE storage IS NOT NULL AND lost_generation IS NULL",
                vec![],
            );
            record.expected_row_count = None;
            self.writer.write(vec![record]).await.map_err(internal)?;
        }
        let generation = UuidTextForm::from(mint_uuid_v7());
        let path = attempt(folder.path(), id, generation);
        let tree = tokio::task::spawn_blocking(move || {
            let parent = if parent.is_present() {
                parent
            } else {
                parent.recreate()?
            };
            parent.create_private_child(path.file_name().ok_or(io::ErrorKind::InvalidInput)?)
        })
        .await
        .map_err(internal)?
        .map_err(internal)?;
        let selected = tree.clone();
        let save = async {
            let identity = tokio::task::spawn_blocking(move || {
                selected.flush_ancestry()?;
                if let Some(missing) = absence {
                    missing.verify()?;
                }
                selected.run_identity()
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            let storage = TransferStorage {
                generation,
                identity,
                retired: false,
            };
            let encoded = serde_json::to_string(&storage).map_err(internal)?;
            // Recovery for rollback must never reopen an operation or disturb its
            // verified inventory. Only a durable workspace checkpoint needs a new tree.
            let update = if rollback {
                "UPDATE session_transfers SET storage=?1, lost_generation=NULL
                 WHERE id=?2 AND storage=?3 AND incoming=1 AND phase IN ('canceled','failed')
                   AND EXISTS (SELECT 1 FROM session_transfer_blocks WHERE transfer_id=?2
                     AND number=0 AND workspace_inventory IS NOT NULL)"
            } else {
                "UPDATE session_transfers SET storage=?, lost_generation=NULL, verified=0,
                    phase=CASE WHEN incoming=1 THEN 'sending' ELSE 'preparing' END
                 WHERE id=? AND storage IS ? AND
                    ((incoming=0 AND phase='preparing') OR
                     (incoming=1 AND phase IN ('sending','checking')))"
            };
            writes.push(statement(
                update,
                vec![encoded.into(), id.to_string().into(), previous.into()],
            ));
            ready()?;
            if op.incoming && !rollback {
                self.write(op.destination, writes).await?;
                op.phase = Phase::Sending;
            } else {
                self.writer.write(writes).await.map_err(internal)?;
            }
            op.storage = Some(storage);
            Ok(())
        }
        .await;
        if let Err(error) = save {
            tokio::task::spawn_blocking(move || tree.remove_durable())
                .await
                .map_err(internal)?
                .map_err(internal)?;
            return Err(error);
        }
        if op.incoming {
            Ok(tree)
        } else {
            Ok(tree.with_capture_space(self.admission.capture_space()))
        }
    }

    pub(super) async fn selected(
        &self,
        id: SessionTransferId,
        storage: TransferStorage,
    ) -> Result<StoredTree, HandlerError> {
        let folder = self.data_folder.clone();
        let generation = storage.generation;
        let (selected, identity) = tokio::task::spawn_blocking(move || {
            let selected = folder.select(&attempt(folder.path(), id, generation))?;
            if selected.is_present() {
                selected.require_recorded_tree(&storage.identity)?;
            }
            Ok::<_, io::Error>((selected, storage.identity))
        })
        .await
        .map_err(internal)?
        .map_err(internal)?;
        if selected.is_present() {
            return Ok(selected);
        }
        let lost = self
            .read(move |db| {
                Ok(db.query_row(
                    "SELECT lost_generation IS ? FROM session_transfers WHERE id=?",
                    [generation.text().as_str(), &id.to_string()],
                    |row| row.get::<_, bool>(0),
                )?)
            })
            .await?;
        tokio::task::spawn_blocking(move || {
            if lost {
                // Still require the original data root. Never accept a divergent occupant.
                selected.require_run(&identity)?;
            } else {
                selected.require_recorded_tree(&identity)?;
            }
            Ok::<_, io::Error>(selected)
        })
        .await
        .map_err(internal)?
        .map_err(internal)
    }

    pub(super) async fn storage(&self, op: &Operation) -> Result<StoredTree, HandlerError> {
        let root = self
            .selected(op.plan.transfer_id, op.storage.clone().ok_or_else(changed)?)
            .await?;
        if op.incoming || !root.is_present() {
            return Err(changed());
        }
        // Replaying a frozen source is a comparison only. A missing record
        // may not be replaced with a fresh, unverified capture.
        Ok(root.with_capture_space(Arc::new(|_| Err(io::ErrorKind::NotFound.into()))))
    }

    pub(super) async fn rollback_storage(
        &self,
        op: &mut Operation,
    ) -> Result<Option<StoredTree>, HandlerError> {
        let id = op.plan.transfer_id;
        let root = self
            .selected(id, op.storage.clone().ok_or_else(changed)?)
            .await?;
        let checkpoint = self
            .read(move |db| {
                Ok(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM session_transfer_blocks
                   WHERE transfer_id=? AND number=0 AND workspace_receipt IS NOT NULL)",
                    [id.to_string()],
                    |row| row.get::<_, bool>(0),
                )?)
            })
            .await?;
        if !checkpoint || (op.plan.project_id.is_some() && op.plan.files.is_none()) {
            // A partial delivery can have no first page or workspace at all.
            return Ok(root.is_present().then_some(root));
        }
        let root = if root.is_present() {
            // A terminal operation has already released its transfer reservation.
            // Rehydrating missing metadata must respect other active uploads.
            drop(self.admission.reserve_transfer(0).await.map_err(internal)?);
            root
        } else {
            self.allocate(op, Allocation::Rollback(root), || Ok(()))
                .await?
        };
        Ok(Some(
            root.with_capture_space(self.admission.capture_space()),
        ))
    }

    pub(super) async fn clear(&self, op: &Operation) -> Result<(), HandlerError> {
        let id = op.plan.transfer_id;
        let Some(storage) = op.storage.clone() else {
            return Ok(());
        };
        let tree = self.selected(id, storage.clone()).await?;
        if tree.is_present() || !storage.retired {
            tokio::task::spawn_blocking(move || tree.remove_durable())
                .await
                .map_err(internal)?
                .map_err(internal)?;
        }
        if storage.retired {
            return Ok(());
        }
        let retain = !HeldFolder::DURABLE_DIRECTORY_FLUSH
            && matches!(op.phase, Phase::Complete | Phase::Canceled | Phase::Failed);
        let original = serde_json::to_string(&storage).map_err(internal)?;
        let retired = if retain {
            let mut storage = storage;
            storage.retired = true;
            Some(serde_json::to_string(&storage).map_err(internal)?)
        } else {
            None
        };
        self.writer
            .write(vec![
                blocks::clear(&id),
                statement(
                    "UPDATE session_transfers SET storage=? WHERE id=? AND storage=?",
                    vec![retired.into(), id.to_string().into(), original.into()],
                ),
            ])
            .await
            .map_err(internal)?;
        Ok(())
    }
}
