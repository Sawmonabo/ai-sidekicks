//! Large files keep their evidence on the checkout's disk. A take returns just the rows the
//! session has to write under its shadow lock.

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{
    FILE_CHANGE_TIMES_MAY_MISS_WRITES, RegularFileOpen, file_facts_of, open_regular_file,
};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::wsl::distribution_place;

use super::versions::checkout_path;
use super::{BeforeCapture, OpenWindow, WindowFailure, WindowRecorder, push_taken_shadow};
use crate::checkpoints::after_images::{AfterImage, read_path};
use crate::checkpoints::shadows::{ShadowComparison, ShadowPlaces, ShadowTaken, compare_shadow};
use crate::checkpoints::store::CommandWindowId;
use crate::checkpoints::store::shadows::{
    Shadow, ShadowContent, ShadowId, VolumeFolder, link_window_shadow_statement,
    retire_current_shadow_statement, volume_folders,
};

/// Which side of a command needs the clone.
#[derive(Serialize, Deserialize)]
pub(super) enum Take {
    /// Reuse an earlier copy only where unchanged timestamps prove no intervening writes.
    Open,
    /// Observe a known large result before the command's closing Git scan.
    Result,
    /// Prepare a newly discovered path for future windows.
    Current,
}

/// The listed paths to take afresh. An opening can reuse an unchanged current shadow.
#[derive(Serialize, Deserialize)]
pub(in crate::checkpoints) struct ShadowUpdate {
    pub(in crate::checkpoints) source: CheckoutSource,
    pub(super) listed: Vec<PathBuf>,
    pub(super) current: HashMap<FilesystemPath, Shadow>,
    pub(super) taken_at: Timestamp,
    pub(super) take: Take,
}

/// A closing clone is provisional until the checkout listing agrees with it.
#[derive(Serialize, Deserialize)]
pub(super) struct ClosingObservation {
    pub(super) image: AfterImage,
    pub(super) result: Option<ShadowId>,
}

/// The retired and fresh shadows belong to the same database write as the command window.
#[derive(Default, Serialize, Deserialize)]
pub(in crate::checkpoints) struct UpdatedShadows {
    retire: Vec<FilesystemPath>,
    taken: Vec<(Shadow, Option<VolumeFolder>)>,
    pub(super) links: Vec<ShadowId>,
    // The first closing observation also matters if a file shrank or disappeared.
    pub(super) first: HashMap<FilesystemPath, ClosingObservation>,
    pub(super) absent_before: Vec<PathBuf>,
    pub(super) unnamable: usize,
}

impl UpdatedShadows {
    /// Once the opening links are removed, retain only the clones that
    /// can verify a changed file at restore time. The final image and
    /// this window's hold on that clone are written together.
    pub(super) fn keep_results(
        &self,
        window: CommandWindowId,
        images: &mut HashMap<FilesystemPath, AfterImage>,
        statements: &mut Vec<WriteStatement>,
    ) -> bool {
        let fresh: HashMap<_, _> = self
            .taken
            .iter()
            .map(|(shadow, _)| (&shadow.path, shadow))
            .collect();
        let mut complete = self.unnamable == 0;
        for (path, image) in images {
            let AfterImage::Large { facts, shadow, .. } = image else {
                continue;
            };
            let Some(saved) = fresh.get(path).filter(|saved| {
                saved.facts == Some(*facts) && matches!(saved.content, ShadowContent::Cloned { .. })
            }) else {
                *image = AfterImage::Unverified;
                complete = false;
                continue;
            };
            *shadow = Some(saved.shadow_id);
            statements.push(link_window_shadow_statement(window, saved.shadow_id));
        }
        complete
    }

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
            let Some(path) = checkout_path(None, &self.source.checkout_root, &relative) else {
                shadows.unnamable += 1;
                continue;
            };
            if let Some(shadow) = self.current.get(&path) {
                if matches!(self.take, Take::Open)
                    && !FILE_CHANGE_TIMES_MAY_MISS_WRITES
                    && let Ok(RegularFileOpen::Opened(file)) =
                        open_regular_file(&self.source.checkout_root, &relative)
                    && compare_shadow(shadow, file_facts_of(&file).ok())
                        == ShadowComparison::Unchanged
                {
                    shadows.links.push(shadow.shadow_id);
                    continue;
                }
                shadows.retire.push(path.clone());
            }
            if matches!(self.take, Take::Result) {
                let image = read_path(&self.source.checkout_root, &path);
                let large = matches!(image, AfterImage::Large { .. });
                shadows.first.insert(
                    path.clone(),
                    ClosingObservation {
                        image,
                        result: None,
                    },
                );
                if !large {
                    continue;
                }
            }
            let first = shadows.first.get_mut(&path);
            match places.take_shadow(&self.source.checkout_root, &relative, path, self.taken_at) {
                ShadowTaken::Gone => {
                    if let Some(first) = first {
                        first.image = AfterImage::Unverified;
                    } else {
                        shadows.absent_before.push(relative);
                    }
                }
                ShadowTaken::Taken {
                    shadow,
                    volume_folder,
                } => {
                    if let Some(first) = first {
                        first.result = Some(shadow.shadow_id);
                        if !matches!(&first.image, AfterImage::Large { facts, .. }
                            if Some(*facts) == shadow.facts)
                        {
                            first.image = AfterImage::Unverified;
                        }
                    }
                    shadows.links.push(shadow.shadow_id);
                    shadows.taken.push((shadow, volume_folder));
                }
            }
        }
        shadows
    }
}

impl WindowRecorder {
    /// For known large files the clone itself is the first closing
    /// observation. A later clone could include a same-size editor write,
    /// even with identical file times. Retain the result under the open
    /// window until close exchanges its links or startup recovers it.
    pub(super) async fn capture_large_results(
        &self,
        id: CommandWindowId,
        window: &OpenWindow,
        before: &BeforeCapture,
        taken_at: Timestamp,
    ) -> Result<UpdatedShadows, WindowFailure> {
        if before.shadows.is_empty() {
            return Ok(UpdatedShadows::default());
        }
        let session = window.session_id;
        let hold = self.shadow_lock.acquire(session).await;
        let result = self
            .update_shadows(
                &hold,
                window.checkout.place.as_ref(),
                ShadowUpdate {
                    source: window.checkout.source.clone(),
                    current: self.current_shadows(session).await?,
                    listed: before.shadows.clone(),
                    taken_at,
                    take: Take::Result,
                },
            )
            .await?;
        let mut statements = result.statements(session);
        statements.extend(
            result
                .links
                .iter()
                .map(|shadow| link_window_shadow_statement(id, *shadow)),
        );
        if !statements.is_empty() {
            self.writer.write(statements).await?;
        }
        Ok(result)
    }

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
