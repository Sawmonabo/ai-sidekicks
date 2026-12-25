//! Large files keep their evidence on the checkout's disk. A take returns just the rows the
//! session has to write under its shadow lock.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::file_facts;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::wsl::distribution_place;

use super::versions::checkout_path;
use super::{WindowFailure, WindowRecorder, push_taken_shadow};
use crate::checkpoints::shadows::{ShadowComparison, ShadowPlaces, ShadowTaken, compare_shadow};
use crate::checkpoints::store::shadows::{
    Shadow, ShadowId, VolumeFolder, retire_current_shadow_statement, volume_folders,
};

/// The listed paths to take afresh. An opening can reuse an unchanged current shadow.
#[derive(Serialize, Deserialize)]
pub(in crate::checkpoints) struct ShadowUpdate {
    pub(in crate::checkpoints) source: CheckoutSource,
    pub(super) listed: Vec<PathBuf>,
    pub(super) current: HashMap<FilesystemPath, Shadow>,
    pub(super) taken_at: Timestamp,
    pub(super) link_unchanged: bool,
}

/// The retired and fresh shadows belong to the same database write as the command window.
#[derive(Default, Serialize, Deserialize)]
pub(in crate::checkpoints) struct UpdatedShadows {
    retire: Vec<FilesystemPath>,
    taken: Vec<(Shadow, Option<VolumeFolder>)>,
    pub(super) links: Vec<ShadowId>,
    pub(super) absent_before: HashSet<PathBuf>,
    pub(super) unnamable: usize,
}

impl UpdatedShadows {
    pub(super) fn statements(&self, session: SessionId) -> Vec<WriteStatement> {
        let mut statements = self
            .retire
            .iter()
            .map(|path| retire_current_shadow_statement(session, path))
            .collect();
        for (shadow, volume) in &self.taken {
            push_taken_shadow(&mut statements, shadow, volume.as_ref());
        }
        statements
    }
}

impl ShadowUpdate {
    /// Takes each path's evidence under its real checkout root.
    pub(in crate::checkpoints) fn take(self, places: &mut ShadowPlaces) -> UpdatedShadows {
        let mut shadows = UpdatedShadows::default();
        for relative in self.listed {
            let Some(path) = checkout_path(&self.source.checkout_root, &relative) else {
                shadows.unnamable += 1;
                continue;
            };
            if let Some(shadow) = self.current.get(&path) {
                if self.link_unchanged
                    && compare_shadow(shadow, file_facts(Path::new(path.as_str())).ok())
                        == ShadowComparison::Unchanged
                {
                    shadows.links.push(shadow.shadow_id);
                    continue;
                }
                shadows.retire.push(path.clone());
            }
            match places.take_shadow(&self.source.checkout_root, &relative, path, self.taken_at) {
                ShadowTaken::Gone => {
                    shadows.absent_before.insert(relative);
                }
                ShadowTaken::Taken {
                    shadow,
                    volume_folder,
                } => {
                    shadows.links.push(shadow.shadow_id);
                    shadows.taken.push((shadow, volume_folder));
                }
            }
        }
        shadows
    }
}

impl WindowRecorder {
    pub(super) async fn shadow_folders(
        &self,
        hold: &KeyHold<'_, SessionId>,
    ) -> Result<Vec<VolumeFolder>, WindowFailure> {
        let session = *hold.key();
        self.pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, WindowFailure>(volume_folders(reader, session)?)
            })
            .await
    }

    pub(super) async fn update_shadows(
        &self,
        hold: &KeyHold<'_, SessionId>,
        place: Option<&Place>,
        update: ShadowUpdate,
    ) -> Result<UpdatedShadows, WindowFailure> {
        if let Some(distribution) = distribution_place(place) {
            let folders = self.shadow_folders(hold).await?;
            return crate::checkpoints::distribution::take(
                self.packing.git(),
                distribution,
                *hold.key(),
                folders,
                update,
            )
            .await
            .map_err(WindowFailure::ShadowPlaces);
        }
        let places = self.shadow_places(hold).await?;
        let source = update.source.clone();
        source
            .read_checked(self.packing.git(), async {
                Ok(self
                    .packing
                    .folder_work()
                    .run_blocking(move || update.take(&mut lock(&places)))
                    .await?)
            })
            .await
            .map_err(WindowFailure::ShadowPlaces)
    }
}

/// After the delete commits, a clone no longer named by any row can be removed.
pub(in crate::checkpoints) fn reclaim(places: &ShadowPlaces, unused: &[Shadow]) {
    for shadow in unused {
        if let Err(error) = places.remove_shadow_clone(shadow) {
            tracing::warn!(
                shadow_id = shadow.shadow_id.text().as_str(),
                error = &error as &(dyn Error + 'static),
                "an unused shadow's clone could not be removed"
            );
        }
    }
}
