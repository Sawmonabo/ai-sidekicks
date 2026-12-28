//! Transfer records are direct children of the operation's held private directory.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read as _, Write as _};
use std::path::Path;

use serde::Serialize;
use serde::de::DeserializeOwned;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::HeldTemporary;
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_store::database::writer::history::METADATA_BYTES;

use super::TransferError;

pub(super) fn open(root: &StoredTree, name: &str) -> io::Result<BufReader<File>> {
    let (file, _) = root
        .held()?
        .open_isolated_file(root.path(), Path::new(name))?
        .ok_or(io::ErrorKind::NotFound)?;
    Ok(BufReader::new(file))
}

/// Decode a metadata record directly from the selected operation. Refuse a changed
/// directory or a record larger than the history metadata budget.
pub fn read<T: DeserializeOwned>(root: &StoredTree, name: &str) -> Result<T, TransferError> {
    let input = open(root, name)?;
    let limit = METADATA_BYTES as u64;
    if input.get_ref().metadata()?.len() > limit {
        return Err(too_large());
    }
    let mut bounded = input.take(limit + 1);
    let decoded = serde_json::from_reader(&mut bounded)?;
    if bounded.limit() == 0 {
        return Err(too_large());
    }
    root.verify()?;
    Ok(decoded)
}

pub(super) fn write(
    root: &StoredTree,
    name: &str,
    value: &impl Serialize,
) -> Result<(), TransferError> {
    write_transfer_file(root, name, |file| {
        serde_json::to_writer(file, value)?;
        Ok(())
    })
}

/// Stream one file to private storage, publishing only under the original operation.
/// Fails if the writer fails, an owner changes or the destination already exists.
pub fn write_transfer_file<T>(
    root: &StoredTree,
    name: &str,
    write: impl FnOnce(&mut BufWriter<&File>) -> Result<T, TransferError>,
) -> Result<T, TransferError> {
    let held = root.held()?;
    let mut stage =
        HeldTemporary::create_private(held, root.path(), || mint_uuid_v7().to_string().into())
            .map_err(io::Error::other)?;
    let mut file = BufWriter::new(stage.file());
    let result = write(&mut file)?;
    file.flush()?;
    drop(file);
    stage.file().sync_all()?;
    stage.publish_new_while(Path::new(name), || root.verify())?;
    held.flush(root.path())?;
    stage.keep();
    Ok(result)
}

pub(super) async fn private_folder(
    root: &StoredTree,
    name: &'static str,
) -> io::Result<StoredTree> {
    let owner = root.clone();
    tokio::task::spawn_blocking(move || {
        let path = owner.path().join(name);
        let folder = owner
            .held()?
            .create_held_private_child(owner.path(), name.as_ref())?;
        let selected = owner.descendant(&path)?;
        folder.require_named_entry(&path)?;
        owner.held()?.flush(owner.path())?;
        Ok(selected)
    })
    .await
    .map_err(io::Error::other)?
}

pub(super) async fn marked(root: &StoredTree, name: &'static str) -> Result<bool, TransferError> {
    let root = root.clone();
    tokio::task::spawn_blocking(move || {
        Ok(root
            .held()?
            .open_isolated_file(root.path(), Path::new(name))?
            .is_some())
    })
    .await
    .map_err(io::Error::other)?
}

pub(super) async fn mark(
    root: &StoredTree,
    name: &'static str,
    session: SessionId,
) -> Result<(), TransferError> {
    if !marked(root, name).await? {
        let root = root.clone();
        tokio::task::spawn_blocking(move || write(&root, name, &session))
            .await
            .map_err(io::Error::other)??;
    }
    Ok(())
}

pub(super) fn too_large() -> TransferError {
    TransferError::Refused("The session history is too large to save in one operation")
}
