//! Only operation-owned regular files are admitted as transfer records.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Write as _};
use std::path::Path;

use serde::Serialize;
use serde::de::DeserializeOwned;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{HeldFolder, HeldTemporary};

use super::TransferError;

pub(super) fn open(path: &Path) -> io::Result<BufReader<File>> {
    let root = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let (file, _) = HeldFolder::open_stored(root, root)?
        .open_isolated_file(root, Path::new(name))?
        .ok_or(io::ErrorKind::NotFound)?;
    Ok(BufReader::new(file))
}

pub(super) fn read<T: DeserializeOwned>(path: &Path) -> Result<T, TransferError> {
    Ok(serde_json::from_reader(open(path)?)?)
}

pub(super) fn write(path: &Path, value: &impl Serialize) -> Result<(), TransferError> {
    let root = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let held = HeldFolder::open_stored(root, root)?;
    let mut stage =
        HeldTemporary::create_private(&held, root, || mint_uuid_v7().to_string().into())
            .map_err(io::Error::other)?;
    let mut file = BufWriter::new(stage.file());
    serde_json::to_writer(&mut file, value)?;
    file.flush()?;
    drop(file);
    stage.file().sync_all()?;
    stage.publish_new_while(Path::new(name), || held.require_named_entry(root))?;
    held.flush(root)?;
    stage.keep();
    Ok(())
}

pub(super) async fn private_folder(path: std::path::PathBuf) -> io::Result<std::path::PathBuf> {
    tokio::task::spawn_blocking(move || {
        sidekicks_platforms::create_new_private_folder(&path)?;
        Ok(path)
    })
    .await
    .map_err(io::Error::other)?
}
