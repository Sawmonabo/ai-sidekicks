//! A move records both capture folder names before it commits. Only the relocation
//! writer renames folders. Openers wait for the outcome for their own lineage.

use std::collections::HashMap;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_platforms::{
    HeldFolder, PathRules, RegularFileChange, RegularFileOpen, ReplacementMode, open_regular_file,
    os_text_stable_bytes, wsl,
};
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use super::{
    CAPTURES_SEGMENT, CaptureName, Use, capture_folder_name, path_digest, plain_capture_folder,
};
use crate::git::process::GitRunner;
use crate::git::turn_snapshot::capture_steps::joined;
use crate::git::turn_snapshot::distribution::Task;
use crate::git::turn_snapshot::folder_work::CaptureHold;
use crate::git::turn_snapshot::kept_index::remove_kept_indexes;
use crate::git::turn_snapshot::repack::CapturePacking;
use crate::trust_envelope::same_location;
use crate::wsl::{Request, Work, distribution_place};

// Replaced before each rename. Never infer completion from the folder name alone.
const MOVE_STAMP: &str = ".last-move";

/// One step of a committed move, kept until every owner has the new name.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CaptureMove {
    /// The old common folder as stored in run contexts and command windows.
    pub(crate) from: PathBuf,
    old_name: Sha256Hex,
    new_name: Sha256Hex,
}

impl CaptureMove {
    /// Use the old mount's canonical spelling as it stood when captured. A
    /// replacement symlink at that location belongs to a different checkout.
    pub(crate) async fn resolve(
        git: &GitRunner,
        place: Option<&Place>,
        lineage_id: RepoMountId,
        from: &Path,
        to: &Path,
    ) -> io::Result<Self> {
        let old_name = recorded_name(place, lineage_id, from)?;
        if name_in(git, place, lineage_id, from).await? != old_name {
            return Err(io::Error::other(
                "the original repository path now resolves elsewhere",
            ));
        }
        let new_name = name_in(git, place, lineage_id, to).await?;
        if new_name != recorded_name(place, lineage_id, to)? {
            return Err(io::Error::other(
                "the new repository changed during the move",
            ));
        }
        Ok(Self {
            from: from.to_owned(),
            old_name,
            new_name,
        })
    }
}

/// One verified move in a mount lineage.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CaptureCarry {
    mount: RepoMountId,
    lineage_id: RepoMountId,
    old_name: Sha256Hex,
    new_name: Sha256Hex,
    moved_to: PathBuf,
}

/// An unresolved guest may still write. Only a confirmed refusal can leave points behind.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RelocationError {
    /// The owner is no longer being modified.
    #[error(transparent)]
    Failed(#[from] io::Error),
    /// The owner's final location is not known yet.
    #[error("the distribution has not confirmed the move")]
    Unconfirmed(#[source] io::Error),
}

impl CaptureCarry {
    /// Reserve a vacant destination when no Git store can follow this move.
    /// A previous store at the same name stays untouched. Fails if its name
    /// cannot be isolated or this owner's storage is closing.
    pub(crate) async fn prepare_fresh(
        packing: &CapturePacking,
        data: &Path,
        owner: &Path,
        lineage: RepoMountId,
        place: Option<&Place>,
        common: &Path,
    ) -> io::Result<()> {
        let name = recorded_name(place, lineage, common)?;
        if CaptureName::read(owner, lineage, name.as_str())
            .await?
            .state
            == Use::Vacant
        {
            return Ok(());
        }
        let hold = CaptureHold::owner(data, owner)?;
        let owner = owner.to_owned();
        let work = packing.folder_work().clone();
        packing
            .folder_work()
            .finish_capture(hold, async move {
                // Read again under the hold. Each retired spelling is durable, so a
                // restart continues from the first name still available to openers.
                for _ in 0..super::MAX_CAPTURE_NAMES {
                    let candidate = CaptureName::read(&owner, lineage, name.as_str()).await?;
                    if candidate.state == Use::Vacant {
                        return Ok(());
                    }
                    candidate.retire(&work).await?;
                }
                Err(io::Error::other("all capture names are occupied"))
            })
            .await?
    }

    /// Check the persisted digests against the canonical paths recorded on
    /// the two mounts without asking the old filesystem to resolve anything.
    pub(crate) fn from_move(
        mount: RepoMountId,
        lineage_id: RepoMountId,
        place: Option<&Place>,
        step: &CaptureMove,
        from: &Path,
        moved_to: PathBuf,
    ) -> Option<Self> {
        if !same_location(place, &step.from, from)
            || step.old_name != recorded_name(place, lineage_id, from).ok()?
            || step.new_name != recorded_name(place, lineage_id, &moved_to).ok()?
        {
            return None;
        }
        Some(Self {
            mount,
            lineage_id,
            old_name: step.old_name.clone(),
            new_name: step.new_name.clone(),
            moved_to,
        })
    }

    /// The common folder that provides objects after the move.
    pub(crate) fn moved_to(&self) -> &Path {
        &self.moved_to
    }

    /// Rename through the same packing service as captures. A failed guest reply
    /// can follow a successful rename. Check the shared data mount before deciding.
    pub(crate) async fn relocate(
        &self,
        packing: &CapturePacking,
        place: Option<&Place>,
        owner: &Path,
    ) -> Result<bool, RelocationError> {
        // On restart, only a store stamped by this mount's move can be
        // accepted as a rename whose reply or database write was lost.
        let from = self.source(owner).await?;
        if from.state != Use::Owned {
            let found = self.landed(packing, owner).await?;
            if !found && from.state == Use::Occupied {
                return Err(io::Error::other("the capture source is not owned").into());
            }
            return Ok(found);
        }
        let Some(distribution) = distribution_place(place) else {
            self.relocate_here(packing, owner).await?;
            return Ok(true);
        };
        let relative = wsl::data_relative(packing.spawner(), owner)?;
        let task = Task::Relocate(relative.clone(), Box::new(self.clone()));
        let result = wsl::write_request::<()>(
            packing.spawner(),
            distribution,
            &relative,
            &Request(Work::Snapshot(task)),
            None::<&()>,
            wsl::WritePolicy::Relocate,
        )
        .await;
        if let Err(error) = result {
            wsl::confirm_relocations(packing.spawner(), &relative)
                .await
                .map_err(RelocationError::Unconfirmed)?;
            if self.old_name != self.new_name && self.landed(packing, owner).await? {
                return Ok(true);
            }
            return Err(error.into());
        }
        Ok(true)
    }

    // The move's own durable id travels inside the source in the rename.
    // A project that returns to an old location can encounter an earlier
    // refusal's store there, even if no captures were made in between.
    async fn landed(
        &self,
        packing: &CapturePacking,
        owner: &Path,
    ) -> Result<bool, RelocationError> {
        let to = self
            .destination(owner)
            .await
            .map_err(RelocationError::Unconfirmed)?;
        if to.state == Use::Vacant {
            return Ok(false);
        }
        if to.state == Use::Owned {
            let root = owner.to_owned();
            let stamp_path = Path::new(CAPTURES_SEGMENT).join(&to.name).join(MOVE_STAMP);
            let mount = self.mount;
            let matches = joined(
                tokio::task::spawn_blocking(move || {
                    let RegularFileOpen::Opened(file) = open_regular_file(&root, &stamp_path)?
                    else {
                        return Ok(false);
                    };
                    let stamp = mount.text();
                    let mut bytes = Vec::new();
                    file.take(stamp.as_str().len() as u64 + 1)
                        .read_to_end(&mut bytes)?;
                    Ok(bytes == stamp.as_str().as_bytes())
                })
                .await,
            )
            .map_err(RelocationError::Unconfirmed)?;
            if matches {
                return Ok(true);
            }
        }
        to.retire(packing.folder_work())
            .await
            .map_err(RelocationError::Unconfirmed)?;
        Ok(false)
    }

    async fn source(&self, owner: &Path) -> io::Result<CaptureName> {
        CaptureName::read(owner, self.lineage_id, self.old_name.as_str()).await
    }

    async fn destination(&self, owner: &Path) -> io::Result<CaptureName> {
        CaptureName::read(owner, self.lineage_id, self.new_name.as_str()).await
    }

    /// Move one owner's folder locally under the packing locks. If another
    /// entry won the destination, never adopt it as the new capture store.
    pub(crate) async fn relocate_here(
        &self,
        packing: &CapturePacking,
        owner: &Path,
    ) -> io::Result<()> {
        let from = self.source(owner).await?;
        match from.state {
            Use::Vacant => return Err(io::ErrorKind::NotFound.into()),
            Use::Occupied => return Err(io::Error::other("the capture source is not owned")),
            Use::Owned => {}
        }
        if self.old_name == self.new_name {
            let _hold = packing.hold_capture_folder(&from.path).await;
            return joined(
                packing
                    .folder_work()
                    .run_blocking(move || remove_kept_indexes(&from.path))
                    .await,
            );
        }
        let to = self.destination(owner).await?;
        if to.state != Use::Vacant {
            to.retire(packing.folder_work()).await?;
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let mount = self.mount;
        let root = owner.to_owned();
        let folder = Path::new(CAPTURES_SEGMENT).join(&from.name);
        joined(
            packing
                .folder_work()
                .run_blocking(move || {
                    let held =
                        HeldFolder::open_beneath(&root, &folder)?.ok_or(io::ErrorKind::NotFound)?;
                    if held.write_regular_file_while(
                        &root.join(folder),
                        Path::new(MOVE_STAMP),
                        ReplacementMode::Create(0o600),
                        |file| file.write_all(mount.text().as_str().as_bytes()),
                        || Ok(RegularFileChange::Replace),
                    )? {
                        Ok(())
                    } else {
                        Err(io::Error::other(
                            "the capture folder changed during the move",
                        ))
                    }
                })
                .await,
        )?;
        let result = packing
            .move_capture_folder(&from.path, &to.path, &self.moved_to)
            .await;
        if result.is_err() && self.destination(owner).await?.state != Use::Vacant {
            to.retire(packing.folder_work()).await?;
        }
        result
    }
}

// Mount anchors are already real paths. A distribution's canonical path is
// UTF-8, including literal backslashes, even when the store is on Windows.
pub(super) fn recorded_name(
    place: Option<&Place>,
    lineage: RepoMountId,
    common: &Path,
) -> io::Result<Sha256Hex> {
    let text = common.to_str().ok_or(io::ErrorKind::InvalidData)?;
    let id = lineage.text();
    let prefix = Some(id.as_str().as_bytes());
    let digest = if distribution_place(place).is_some() {
        if !PathRules::Posix.names_complete_location(text) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        path_digest(prefix, text.as_bytes())
    } else {
        if !PathRules::NATIVE.names_complete_location(text) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let key: PathBuf = PathRules::NATIVE
            .comparable_components(common)
            .into_iter()
            .collect();
        path_digest(prefix, &os_text_stable_bytes(key.as_os_str()))
    };
    Ok(Sha256Hex::new(digest).expect("a capture name is a SHA-256 digest"))
}

async fn name_in(
    git: &GitRunner,
    place: Option<&Place>,
    lineage: RepoMountId,
    common: &Path,
) -> io::Result<Sha256Hex> {
    if let Some(distribution) = distribution_place(place) {
        let key: PathBuf = wsl::request_if_running(
            git.spawner(),
            distribution,
            &Request(Work::Key(common.into())),
        )
        .await?
        .ok_or(io::ErrorKind::NotConnected)?;
        return recorded_name(place, lineage, &key);
    }
    let digest = capture_folder_name(lineage, common).await?;
    Ok(Sha256Hex::new(digest).expect("a capture name is a SHA-256 digest"))
}

/// Only owners with a store verified at the new location can redirect stale reads.
pub(crate) struct SettledMove {
    /// The disk whose path comparison rules apply.
    pub(crate) place: Option<Place>,
    /// The new common folder.
    pub(crate) to: PathBuf,
    /// Keep purge out until the guarded write publishes the redirect.
    pub(crate) owners: Vec<(PathBuf, Arc<CaptureHold>)>,
}

#[derive(Debug, Default)]
struct Lineage {
    reservations: usize,
    finished: CancellationToken,
    unconfirmed: bool,
    destination: Option<PathBuf>,
    // One current binding per owner. Readers can fetch the old common folder
    // before the move and first ask to open it after every writer has finished.
    current: HashMap<PathBuf, (Option<Place>, PathBuf)>,
}

/// Reservations and verified locations in this daemon run.
#[derive(Clone, Debug, Default)]
pub(crate) struct CaptureCarries {
    lineages: Arc<Mutex<HashMap<RepoMountId, Lineage>>>,
}

/// Wakes every opener once the last overlapping move finishes or its caller stops.
#[derive(Debug)]
pub(crate) struct CaptureReservation {
    carries: CaptureCarries,
    lineage: RepoMountId,
}

impl CaptureCarries {
    /// Reserve before the mount write or startup recovery can admit a fresh capture.
    pub(crate) fn reserve(&self, lineage: RepoMountId) -> CaptureReservation {
        let mut lineages = lock(&self.lineages);
        let state = lineages.entry(lineage).or_default();
        if state.reservations == 0 {
            state.finished = CancellationToken::new();
        }
        state.reservations += 1;
        CaptureReservation {
            carries: self.clone(),
            lineage,
        }
    }

    /// A missing guest reply or database failure leaves the durable job for recovery.
    pub(crate) fn pending(&self, lineage: RepoMountId) {
        lock(&self.lineages).entry(lineage).or_default().unconfirmed = true;
    }

    /// Record only the owners whose guarded write succeeded.
    pub(crate) fn record(&self, lineage: RepoMountId, movement: Option<SettledMove>) {
        let mut lineages = lock(&self.lineages);
        let state = lineages.entry(lineage).or_default();
        state.unconfirmed = false;
        state.destination = movement.as_ref().map(|movement| movement.to.clone());
        if let Some(movement) = movement {
            for (owner, _hold) in movement.owners {
                state
                    .current
                    .insert(owner, (movement.place.clone(), movement.to.clone()));
            }
        }
    }

    /// Remove all redirect targets when their owner is purged.
    pub(crate) fn forget_owner(&self, owner: &Path) {
        lock(&self.lineages).retain(|_, state| {
            state.current.remove(owner);
            state.reservations != 0 || state.unconfirmed || !state.current.is_empty()
        });
    }

    /// Wait for all moves while admitting a newly bound checkout.
    pub(crate) async fn wait(&self, lineage: RepoMountId) -> io::Result<()> {
        loop {
            let finished = {
                let lineages = lock(&self.lineages);
                let Some(state) = lineages.get(&lineage) else {
                    return Ok(());
                };
                if state.reservations == 0 {
                    if state.unconfirmed {
                        return Err(io::Error::other("the capture move has not been confirmed"));
                    }
                    return Ok(());
                }
                state.finished.clone()
            };
            finished.cancelled().await;
        }
    }

    /// Resolve a stale read. A store left behind under its own name always
    /// takes precedence over the current location of this lineage's new captures.
    pub(crate) async fn settled(
        &self,
        lineage: RepoMountId,
        owner: &Path,
        common: &Path,
    ) -> io::Result<PathBuf> {
        self.wait(lineage).await?;
        if common == plain_capture_folder(owner, lineage) {
            return Ok(common.to_owned());
        }
        let current = lock(&self.lineages).get(&lineage).and_then(|state| {
            let (place, to) = state.current.get(owner)?;
            let destination = state.destination.as_deref()?;
            (!same_location(place.as_ref(), destination, common))
                .then(|| (place.clone(), to.clone()))
        });
        if let Some((place, to)) = current
            && !same_location(place.as_ref(), common, &to)
        {
            let name = recorded_name(place.as_ref(), lineage, common)?;
            if CaptureName::read(owner, lineage, name.as_str())
                .await?
                .state
                != Use::Owned
            {
                return Ok(to);
            }
        }
        Ok(common.to_owned())
    }
}

impl Drop for CaptureReservation {
    fn drop(&mut self) {
        let mut lineages = lock(&self.carries.lineages);
        let Some(state) = lineages.get_mut(&self.lineage) else {
            return;
        };
        state.reservations -= 1;
        if state.reservations == 0 {
            state.finished.cancel();
            if !state.unconfirmed && state.current.is_empty() {
                lineages.remove(&self.lineage);
            }
        }
    }
}
