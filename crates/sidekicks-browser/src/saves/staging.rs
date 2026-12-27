//! Incoming downloads are temporary. Only a transfer folder created by a previous
//! daemon belongs to startup cleanup. Held saves live outside these folders.

use std::fs::{self, File};
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use sidekicks_contracts::preview::staging::PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{HeldFolder, create_missing_private_folders, volume_free_bytes};

use sidekicks_std::mutex_lock::lock;

use super::{check_id, output_folder};
use crate::cdp::Result;
use crate::pages::Refusal;

const MARKER: &str = ".preview-incoming";
const PREFIX: &str = "incoming-";

/// A single private staging directory leased for this daemon lifetime.
#[derive(Clone)]
pub struct Staging(Arc<Incoming>);

struct Incoming {
    data: PathBuf,
    path: PathBuf,
    held: HeldFolder,
    folders: Mutex<()>,
}

impl Staging {
    /// Called once under the daemon data-folder lock, before either host can write.
    pub async fn start(data: &Path) -> Result<Self> {
        let data = data.to_owned();
        tokio::task::spawn_blocking(move || {
            let root = data.join("preview-staging");
            create_missing_private_folders(&root)?;
            let parent = HeldFolder::open_stored(&data, &root)?;
            for entry in fs::read_dir(&root)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let name = entry.file_name();
                let Some(id) = name
                    .to_str()
                    .and_then(|name| name.strip_prefix(PREFIX))
                    .filter(|id| check_id(id).is_ok())
                else {
                    continue;
                };
                if let Err(error) = retire(&root, &entry.path(), id) {
                    tracing::warn!(
                        error = error.as_ref(),
                        "Couldn't retire a Preview transfer folder"
                    );
                }
            }
            let id = mint_uuid_v7().to_string();
            let name = format!("{PREFIX}{id}");
            let held = parent.create_held_private_child(&root, name.as_ref())?;
            let path = root.join(name);
            let mut marker = File::create_new(path.join(MARKER))?;
            marker.write_all(id.as_bytes())?;
            marker.sync_all()?;
            held.require_named_entry(&path)?;
            Ok(Self(Arc::new(Incoming {
                data,
                path,
                held,
                folders: Mutex::new(()),
            })))
        })
        .await?
    }

    /// Chromium writes each item directly under this folder's random file id.
    pub fn folder(&self) -> &Path {
        &self.0.path
    }

    /// Open an unnamed receipt for a remote save, anchored to the verified transfer folder.
    pub fn temporary_file(&self) -> std::io::Result<File> {
        self.0
            .held
            .temporary_file(self.folder(), Path::new(&mint_uuid_v7().to_string()))
    }

    pub(super) async fn discard(&self, id: &str) -> Result<()> {
        self.0.held.require_named_entry(self.folder())?;
        for name in [id.to_owned(), format!("{id}.crdownload")] {
            match tokio::fs::remove_file(self.folder().join(name)).await {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    pub(super) async fn finish(
        &self,
        id: &str,
        session: SessionId,
        name: String,
    ) -> Result<PathBuf> {
        let incoming = Arc::clone(&self.0);
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || {
            let source = incoming.path.join(&id);
            let (_original, facts) = incoming
                .held
                .open_isolated_file(&incoming.path, Path::new(&id))?
                .ok_or(Refusal::FilePath)?;
            if volume_free_bytes(&source)? < PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES {
                return Err("Insufficient free space to finish this download.".into());
            }
            let folder = output_folder(&incoming.data, session);
            create_missing_private_folders(&folder)?;
            let output = HeldFolder::open_stored(&incoming.data, &folder)?;
            let name = if Path::new(&name).file_name() == Some(name.as_ref())
                && !name.contains(['/', '\\', ':'])
            {
                name
            } else {
                "download".to_owned()
            };
            let session_folder = incoming.path.join(session.text().as_str());
            // Don't let a concurrent completion remove the empty session folder
            // between selecting it and giving this transfer a child.
            let folders = lock(&incoming.folders);
            create_missing_private_folders(&session_folder)?;
            let parent = HeldFolder::open_stored(&incoming.path, &session_folder)?;
            let file_folder = session_folder.join(&id);
            let file = parent.create_held_private_child(&session_folder, id.as_ref())?;
            drop(folders);
            let staged = file_folder.join("download");
            let published = (|| -> Result<PathBuf> {
                fs::rename(&source, &staged)?;
                let (_selected, current) = file
                    .open_isolated_file(&file_folder, Path::new("download"))?
                    .ok_or(Refusal::FilePath)?;
                if current.identity != facts.identity {
                    return Err(Refusal::FilePath.into());
                }
                output.require_named_entry(&folder)?;
                let mut target = folder.join(&name);
                match fs::hard_link(&staged, &target) {
                    Ok(()) => {}
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                        target = folder.join(format!("{}-{name}", mint_uuid_v7()));
                        fs::hard_link(&staged, &target)?;
                    }
                    Err(error) => return Err(error.into()),
                }
                Ok(target)
            })();
            if let Err(error) = file.remove_tree(&file_folder, None) {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "Couldn't remove a staged download"
                );
            }
            let _folders = lock(&incoming.folders);
            if let Err(error) = parent.remove_empty(&session_folder)
                && !matches!(
                    error.kind(),
                    ErrorKind::DirectoryNotEmpty | ErrorKind::NotFound
                )
            {
                tracing::debug!(
                    error = &error as &dyn std::error::Error,
                    "Couldn't release a download folder"
                );
            }
            published
        })
        .await?
    }
}

fn retire(root: &Path, path: &Path, id: &str) -> Result<()> {
    let held = HeldFolder::open_stored(root, path)?;
    let Some((marker, _)) = held.open_isolated_file(path, Path::new(MARKER))? else {
        return Ok(());
    };
    let mut saved = Vec::new();
    marker.take(64).read_to_end(&mut saved)?;
    if saved == id.as_bytes() {
        held.remove_tree(path, None)?;
    }
    Ok(())
}
