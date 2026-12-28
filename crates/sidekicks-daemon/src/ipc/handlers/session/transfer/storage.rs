//! Private operation folders. No peer can name a local receipt, a prepared provider
//! file, a repository root, or another operation's staging tree.

use std::io;
use std::path::{Component, Path};

use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::transfer::SessionTransferId;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::data_folder::removal::{RunFolderIdentity, StoredTree};

use super::store::{Operation, statement};
use super::{SessionTransfers, blocks, changed, internal, refuse};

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
                .is_ok_and(|index| index.to_string() == number)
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
        let folder = self.data_folder.clone();
        let path = folder.path().join("transfers").join(id.to_string());
        let required = op.total.get();
        let tree = folder.create_run(path).await.map_err(internal)?;
        let selected = tree.clone();
        let result = tokio::task::spawn_blocking(move || {
            let identity = selected.run_identity()?;
            let space = sidekicks_platforms::volume_free_bytes(selected.path())?;
            Ok::<_, io::Error>((identity, space))
        })
        .await
        .map_err(internal)?;
        let save = async {
            let (identity, space) = result.map_err(internal)?;
            if space < required {
                return Err(refuse("Free space on the receiving computer"));
            }
            let encoded = serde_json::to_string(&identity).map_err(internal)?;
            self.writer
                .write(vec![statement(
                    "UPDATE session_transfers SET storage=? WHERE id=? AND storage IS NULL
                    AND phase IN ('preparing','sending')",
                    vec![encoded.into(), id.to_string().into()],
                )])
                .await
                .map_err(internal)?;
            op.storage = Some(identity);
            Ok(())
        }
        .await;
        if let Err(error) = save {
            tokio::task::spawn_blocking(move || tree.remove())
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
        identity: RunFolderIdentity,
    ) -> Result<StoredTree, HandlerError> {
        let folder = self.data_folder.clone();
        tokio::task::spawn_blocking(move || {
            let selected = folder.select(&folder.path().join("transfers").join(id.to_string()))?;
            selected.require_run(&identity)?;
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
        let Some(identity) = op.storage.clone() else {
            return Ok(());
        };
        blocks::clear(self, &id).await?;
        let folder = self.data_folder.clone();
        tokio::task::spawn_blocking(move || {
            let tree = folder.select(&folder.path().join("transfers").join(id.to_string()))?;
            tree.require_run(&identity)?;
            tree.remove()
        })
        .await
        .map_err(internal)?
        .map_err(internal)?;
        self.writer
            .write(vec![statement(
                "UPDATE session_transfers SET storage=NULL WHERE id=? AND storage IS NOT NULL",
                vec![id.to_string().into()],
            )])
            .await
            .map_err(internal)?;
        Ok(())
    }
}
