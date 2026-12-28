//! Private operation folders. No peer can name a local receipt, a prepared provider
//! file, a repository root, or another operation's staging tree.

use std::io;
use std::path::{Component, Path, PathBuf};

use sidekicks_artifact::admission::transfer_space;
use sidekicks_contracts::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::transfer::SessionTransferId;
use sidekicks_contracts::wire::id::{UuidTextForm, mint_uuid_v7};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::import::transfer::MAX_NATIVE_FILES;
use sidekicks_store::data_folder::TRANSFERS_FOLDER_NAME;
use sidekicks_store::data_folder::removal::{RunFolderIdentity, StoredTree};

use super::store::{Operation, statement};
use super::{SessionTransfers, blocks, changed, internal};

/// Local attempt and original directory lineage. A crash before the database accepts an
/// attempt can leave only an empty folder. A retry never adopts it or removes an unknown tree.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TransferStorage {
    generation: UuidTextForm,
    identity: RunFolderIdentity,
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

impl SessionTransfers {
    pub(super) async fn allocate(&self, op: &mut Operation) -> Result<StoredTree, HandlerError> {
        let id = op.plan.transfer_id;
        if let Some(identity) = &op.storage {
            return self.selected(id, identity.clone()).await;
        }
        if op.total.get() > blocks::MAX_LEAVES as u64 * ARTIFACT_CHUNK_MAX_BYTES as u64 {
            return Err(changed());
        }
        let total = if op.incoming { op.total.get() } else { 0 };
        let _reservation = self
            .admission
            .reserve_transfer(transfer_space(total, 0, 0))
            .await
            .map_err(internal)?;
        let folder = self.data_folder.clone();
        let generation = UuidTextForm::from(mint_uuid_v7());
        let path = attempt(folder.path(), id, generation);
        let tree = folder.create_run(path).await.map_err(internal)?;
        let selected = tree.clone();
        let save = async {
            let identity = tokio::task::spawn_blocking(move || {
                selected.flush_ancestry()?;
                selected.run_identity()
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            let storage = TransferStorage {
                generation,
                identity,
            };
            let encoded = serde_json::to_string(&storage).map_err(internal)?;
            self.writer
                .write(vec![statement(
                    "UPDATE session_transfers SET storage=? WHERE id=? AND storage IS NULL
                    AND phase IN ('preparing','sending')",
                    vec![encoded.into(), id.to_string().into()],
                )])
                .await
                .map_err(internal)?;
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
        Ok(tree)
    }

    pub(super) async fn selected(
        &self,
        id: SessionTransferId,
        storage: TransferStorage,
    ) -> Result<StoredTree, HandlerError> {
        let folder = self.data_folder.clone();
        tokio::task::spawn_blocking(move || {
            let selected = folder.select(&attempt(folder.path(), id, storage.generation))?;
            selected.require_run(&storage.identity)?;
            if !selected.is_present() {
                return Err(io::Error::from(io::ErrorKind::NotFound));
            }
            Ok::<_, io::Error>(selected)
        })
        .await
        .map_err(internal)?
        .map_err(internal)
    }

    pub(super) async fn storage(&self, op: &Operation) -> Result<StoredTree, HandlerError> {
        self.selected(op.plan.transfer_id, op.storage.clone().ok_or_else(changed)?)
            .await
    }

    pub(super) async fn clear(&self, op: &Operation) -> Result<(), HandlerError> {
        let id = op.plan.transfer_id;
        let Some(storage) = op.storage.clone() else {
            return Ok(());
        };
        let folder = self.data_folder.clone();
        tokio::task::spawn_blocking(move || {
            let tree = folder.select(&attempt(folder.path(), id, storage.generation))?;
            tree.require_run(&storage.identity)?;
            tree.remove_durable()
        })
        .await
        .map_err(internal)?
        .map_err(internal)?;
        self.writer
            .write(vec![
                blocks::clear(&id),
                statement(
                    "UPDATE session_transfers SET storage=NULL WHERE id=? AND storage=?",
                    vec![
                        id.to_string().into(),
                        serde_json::to_string(&op.storage).map_err(internal)?.into(),
                    ],
                ),
            ])
            .await
            .map_err(internal)?;
        Ok(())
    }
}
