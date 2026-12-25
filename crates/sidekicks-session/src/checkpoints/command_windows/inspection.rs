//! Reads a window's paths and shadow evidence where the checkout lives.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_platforms::{FILE_CHANGE_TIMES_MAY_MISS_WRITES, file_facts};
use sidekicks_std::missing_entry::is_gone;
use sidekicks_workspace::git::turn_snapshot::command_capture::TreeChange;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::wsl::distribution_place;

use super::WindowRecorder;
use super::versions::{PlannedContent, WindowChanges, WindowReading, read_window_changes};
use crate::checkpoints::after_images::{AfterImage, read_images};
use crate::checkpoints::put_back::clone_lines;
use crate::checkpoints::shadows::{ShadowComparison, compare_shadow, compare_shadow_prefix};
use crate::checkpoints::store::shadows::{Shadow, ShadowContent, ShadowId};

// Combined old and new bytes one window can read to resolve ambiguous shadow timestamps.
const SHADOW_EVIDENCE_BYTES: usize = 64 * 1024;

/// The evidence read from the window's two trees and the session's earlier edits.
#[derive(Serialize, Deserialize)]
pub(in crate::checkpoints) struct Inspection {
    pub(in crate::checkpoints) source: CheckoutSource,
    pub(super) linked: Vec<Shadow>,
    pub(super) absent_before: HashSet<PathBuf>,
    pub(super) changes: Vec<TreeChange>,
    pub(super) after_left_out: Vec<PathBuf>,
    pub(super) recorded: HashSet<FilesystemPath>,
}

/// The changes within the session's subtree and line counts for its changed clones.
#[derive(Serialize, Deserialize)]
pub(in crate::checkpoints) struct Report {
    pub(super) reading: WindowReading,
    pub(super) counts: HashMap<ShadowId, u64>,
    pub(super) after_images: HashMap<FilesystemPath, AfterImage>,
}

impl WindowRecorder {
    pub(super) async fn inspect(
        &self,
        place: Option<&Place>,
        inspection: Inspection,
    ) -> io::Result<Report> {
        if let Some(distribution) = distribution_place(place) {
            return crate::checkpoints::distribution::inspect(
                self.packing.git(),
                distribution,
                inspection,
            )
            .await;
        }
        let source = inspection.source.clone();
        source
            .read_checked(self.packing.git(), async {
                self.packing
                    .folder_work()
                    .run_blocking(move || inspection.read())
                    .await?
            })
            .await
    }
}

impl Inspection {
    /// Use the checkout's own path rules even for names that resemble separators elsewhere.
    pub(in crate::checkpoints) fn read(self) -> io::Result<Report> {
        let checkout = self.source.checkout_root;
        let mut remaining_bytes = SHADOW_EVIDENCE_BYTES;
        let linked = self
            .linked
            .into_iter()
            .map(|shadow| {
                let now = match file_facts(Path::new(shadow.path.as_str())) {
                    Ok(facts) => Some(facts),
                    Err(error) if is_gone(&error) => None,
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            "a shadow's current file facts could not be read"
                        );
                        return (shadow, ShadowComparison::Unverified);
                    }
                };
                let comparison = match compare_shadow(&shadow, now) {
                    ShadowComparison::Unchanged
                        if FILE_CHANGE_TIMES_MAY_MISS_WRITES
                            && matches!(&shadow.content, ShadowContent::NotKept { .. }) =>
                    {
                        ShadowComparison::Unverified
                    }
                    ShadowComparison::Unverified => compare_shadow_prefix(
                        &shadow,
                        &checkout,
                        &mut remaining_bytes,
                    )
                    .unwrap_or_else(|error| {
                        tracing::warn!(%error, "a shadow's byte evidence could not be read");
                        ShadowComparison::Unverified
                    }),
                    comparison @ (ShadowComparison::Unchanged | ShadowComparison::Changed) => {
                        comparison
                    }
                };
                (shadow, comparison)
            })
            .collect::<Vec<(Shadow, ShadowComparison)>>();
        let mut reading = read_window_changes(&WindowChanges {
            checkout_real_path: &checkout,
            linked_shadows: &linked,
            absent_before: &self.absent_before,
            changes: &self.changes,
            after_left_out: &self.after_left_out,
        });
        let root = self.source.execution_root;
        if root != checkout {
            reading
                .versions
                .retain(|version| Path::new(version.path.as_str()).starts_with(&root));
        }
        let after_images = read_images(
            &checkout,
            reading.versions.iter().map(|version| version.path.clone()),
        );
        // A second change in one checkpoint changes the expected result but keeps
        // the first before-image.
        reading
            .versions
            .retain(|version| !self.recorded.contains(&version.path));
        let changed: HashSet<_> = reading
            .versions
            .iter()
            .filter_map(|version| {
                if let PlannedContent::Shadow(id) = &version.content {
                    Some(*id)
                } else {
                    None
                }
            })
            .collect();
        let clones: Vec<_> = linked
            .iter()
            .filter_map(|(shadow, _)| {
                if let ShadowContent::Cloned { clone_path, .. } = &shadow.content
                    && changed.contains(&shadow.shadow_id)
                {
                    Some((shadow.shadow_id, PathBuf::from(clone_path.as_str())))
                } else {
                    None
                }
            })
            .collect();
        let counts = clones
            .into_iter()
            .filter_map(|(id, path)| match clone_lines(&path, id) {
                Ok(lines) => Some((id, lines)),
                Err(error) => {
                    tracing::warn!(%error, "the preview could not count a clone's lines");
                    None
                }
            })
            .collect();
        Ok(Report {
            reading,
            counts,
            after_images,
        })
    }
}
