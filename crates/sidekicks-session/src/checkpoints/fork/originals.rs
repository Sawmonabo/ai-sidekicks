//! Inherit saved originals only. File-tool copies keep their content names
//! and large versions get fresh clone ids. Never capture a user's current file.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::RegularFileOpen;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::wsl::distribution_place;

use super::super::copies::CopyStore;
use super::super::distribution;
use super::super::put_back::{CheckpointFiles, PutBackError};
use super::super::schema::CheckpointVersionContent;
use super::super::shadows::{CaptureRoot, ShadowFiles, ShadowPlaces};
use super::super::store::shadows::{
    Shadow, ShadowContent, ShadowId, VolumeFolder, delete_owed_folder_statement,
    insert_current_shadow_statement, insert_owed_folder_statement, insert_volume_folder_statement,
    read_shadow, retire_current_shadow_statement, volume_folders,
};
use super::super::store::{StoredCheckpointVersion, insert_version_with_image};
use super::ForkStorage;

/// Ordered writes and the immutable originals they require.
#[derive(Default)]
pub(super) struct Originals {
    versions: Vec<(StoredCheckpointVersion, Option<String>)>,
    copies: HashSet<Sha256Hex>,
    shadows: HashMap<ShadowId, (Shadow, FilesystemPath)>,
    volumes: Vec<VolumeFolder>,
}

/// One clone transferred on its own disk. The source's registration is
/// never reused as the destination's ownership of the new clone.
#[derive(serde::Serialize, serde::Deserialize)]
pub(in crate::checkpoints) struct CloneOriginal {
    parent: SessionId,
    original: Shadow,
    original_volumes: Vec<VolumeFolder>,
    destination: FilesystemPath,
    /// The admitted destination on the machine doing the cloning.
    pub(in crate::checkpoints) checkout: CheckoutSource,
}

/// Registration precedes creation. A crash before the fork commits leaves
/// only the existing obligation to remove this session's private folder.
#[derive(Clone)]
pub(in crate::checkpoints) struct Reservations {
    writer: Arc<DatabaseWriter>,
    session: SessionId,
    place: Option<Place>,
    folders: Arc<Mutex<Vec<VolumeFolder>>>,
}

impl Reservations {
    /// Confirm a new clone destination only after recording it for cleanup.
    pub(in crate::checkpoints) async fn register(&self, mut folder: VolumeFolder) -> bool {
        if folder.session_id != self.session || folder.place.is_some() {
            return false;
        }
        folder.place.clone_from(&self.place);
        if let Err(error) = self
            .writer
            .write(vec![insert_owed_folder_statement(&folder)])
            .await
        {
            tracing::warn!(%error, "the fork's clone folder could not be recorded");
            return false;
        }
        lock(&self.folders).push(folder);
        true
    }

    fn publish(&self, writes: &mut Vec<WriteStatement>) {
        for folder in lock(&self.folders).iter() {
            let mut transfer = delete_owed_folder_statement(folder);
            transfer.expected_row_count = Some(1);
            writes.push(transfer);
            writes.push(insert_volume_folder_statement(folder));
        }
    }
}

impl Originals {
    /// Collect each original once while checking the parent path of each use.
    pub(super) fn add(
        &mut self,
        reader: &Connection,
        parent: SessionId,
        previous: &FilesystemPath,
        version: StoredCheckpointVersion,
        image: Option<String>,
    ) -> Result<(), PutBackError> {
        match &version.version.content {
            CheckpointVersionContent::Copy { hash, .. } => {
                self.copies.insert(hash.clone());
            }
            CheckpointVersionContent::Shadow { shadow_id, .. } => {
                if self.shadows.is_empty() {
                    self.volumes = volume_folders(reader, parent)?;
                }
                let existing = match self.shadows.entry(*shadow_id) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => entry.insert((
                        read_shadow(reader, parent, *shadow_id)?,
                        version.version.path.clone(),
                    )),
                };
                if &existing.0.path != previous || existing.1 != version.version.path {
                    return Err(PutBackError::NoCheckout);
                }
            }
            CheckpointVersionContent::NotKept { .. } | CheckpointVersionContent::Created => {}
        }
        self.versions.push((version, image));
        Ok(())
    }

    /// Materialize originals and prepare their ownership transfer at birth.
    pub(super) async fn keep(
        self,
        files: &CheckpointFiles,
        parent: SessionId,
        kept: &ForkStorage,
        checkout: &CheckoutSource,
        place: Option<&Place>,
        writes: &mut Vec<WriteStatement>,
    ) -> Result<(), PutBackError> {
        let session = kept.session;
        let storage = files.windows.storage();
        if !self.copies.is_empty() {
            let data = storage.clone();
            files
                .folder_work
                .run_blocking(move || {
                    let store = CopyStore::open(data, session)?;
                    for hash in self.copies {
                        store.inherit(parent, &hash).map_err(io::Error::other)?;
                    }
                    Ok::<_, io::Error>(())
                })
                .await??;
        }
        let pending = Reservations {
            writer: Arc::clone(&kept.writer),
            session,
            place: place.cloned(),
            folders: Arc::default(),
        };
        let mut ids = HashMap::new();
        for (id, (original, destination)) in self.shadows {
            let original_volumes = match &original.content {
                ShadowContent::Cloned {
                    volume_id: Some(source),
                    ..
                } => self
                    .volumes
                    .iter()
                    .filter(|volume| &volume.volume_id == source)
                    .cloned()
                    .collect(),
                ShadowContent::Cloned {
                    volume_id: None, ..
                }
                | ShadowContent::NotKept { .. } => Vec::new(),
            };
            let request = CloneOriginal {
                parent,
                original,
                original_volumes,
                destination: destination.clone(),
                checkout: checkout.clone(),
            };
            let folders = lock(&pending.folders).clone();
            let clone = if let Some(guest) = distribution_place(place) {
                distribution::clone_original(
                    files.turn_capture.snapshots().packing().git(),
                    guest,
                    session,
                    folders,
                    request,
                    pending.clone(),
                )
                .await?
            } else {
                let data = CaptureRoot::Native(storage.clone());
                let registration = pending.clone();
                files
                    .folder_work
                    .run_blocking(move || {
                        request.take(&data, session, folders, |folder| {
                            Ok(tokio::runtime::Handle::current()
                                .block_on(registration.register(folder.clone())))
                        })
                    })
                    .await??
            };
            if clone.path != destination
                || clone.session_id != session
                || !matches!(clone.content, ShadowContent::Cloned { .. })
            {
                return Err(PutBackError::NoCheckout);
            }
            ids.insert(id, clone.shadow_id);
            writes.push(insert_current_shadow_statement(&clone));
            writes.push(retire_current_shadow_statement(session, &clone.path));
        }
        pending.publish(writes);
        for (mut version, image) in self.versions {
            if let CheckpointVersionContent::Shadow { shadow_id, .. } = &mut version.version.content
            {
                *shadow_id = ids[&*shadow_id];
            }
            writes.push(insert_version_with_image(
                &version.checkpoint_id,
                &version.version,
                image.as_deref(),
                None,
            ));
        }
        Ok(())
    }
}

impl CloneOriginal {
    /// Require a clone of the saved original on the same disk.
    pub(in crate::checkpoints) fn take(
        self,
        data: &CaptureRoot,
        session: SessionId,
        folders: Vec<VolumeFolder>,
        mut register: impl FnMut(&VolumeFolder) -> io::Result<bool>,
    ) -> io::Result<Shadow> {
        let source = ShadowFiles {
            data,
            session: self.parent,
            volumes: &self.original_volumes,
        };
        let image = source.open(&self.original)?;
        let root = &self.checkout.checkout_root;
        let path = Path::new(self.destination.as_str());
        let relative = path.strip_prefix(root).map_err(io::Error::other)?;
        if !sidekicks_workspace::git::is_checkout_path(relative) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.checkout.require_original()?;
        let mut places = ShadowPlaces::open_at(data.clone(), session, folders)?;
        let clone = places
            .take_shadow(
                root,
                relative,
                Ok(RegularFileOpen::Opened(image.file.try_clone()?)),
                self.destination.clone(),
                self.original.taken_at,
                &mut |folder| {
                    if register(folder)? {
                        Ok(())
                    } else {
                        Err(io::Error::other(
                            "the fork's volume registration was refused",
                        ))
                    }
                },
            )
            .ok_or(io::ErrorKind::NotFound)?;
        if !matches!(clone.content, ShadowContent::Cloned { .. }) {
            return Err(io::Error::other("The saved large file could not be cloned"));
        }
        image.verify()?;
        data.verify()?;
        self.checkout.require_original()?;
        Ok(clone)
    }
}
