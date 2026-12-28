//! Reads a window's paths and shadow evidence where the checkout lives.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{
    FILE_CHANGE_TIMES_MAY_MISS_WRITES, RegularFileOpen, file_facts_of, open_regular_file,
};
use sidekicks_workspace::git::turn_snapshot::capture::LargeFile;
use sidekicks_workspace::git::turn_snapshot::command_capture::TreeChange;
use sidekicks_workspace::git::turn_snapshot::command_capture::evidence::FileEvidence;
use sidekicks_workspace::git::turn_snapshot::repack::CapturedCommit;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::wsl::distribution_place;

use super::WindowRecorder;
use super::large::ClosingObservation;
use super::versions::{
    PlannedContent, WindowChanges, WindowReading, after_file, checkout_path, read_window_changes,
};
use crate::checkpoints::after_images::{AfterImage, read_images, read_path};
use crate::checkpoints::put_back::copy_counting_lines;
use crate::checkpoints::schema::NotKeptReason;
use crate::checkpoints::shadows::{
    CaptureRoot, ShadowComparison, ShadowFiles, compare_shadow, compare_shadow_prefix,
};
use crate::checkpoints::store::shadows::{Shadow, ShadowContent, ShadowId, VolumeFolder};

// Combined old and new bytes one window can read to resolve ambiguous shadow timestamps.
const SHADOW_EVIDENCE_BYTES: usize = 64 * 1024;

/// The evidence read from the window's two trees and the session's earlier edits.
#[derive(Serialize, Deserialize)]
pub(in crate::checkpoints) struct Inspection {
    pub(in crate::checkpoints) source: CheckoutSource,
    pub(super) session: SessionId,
    pub(super) volumes: Vec<VolumeFolder>,
    pub(super) linked: Vec<Shadow>,
    pub(super) first: HashMap<FilesystemPath, ClosingObservation>,
    pub(super) absent_before: Vec<PathBuf>,
    pub(super) turn_exclusions: Vec<PathBuf>,
    pub(super) changes: Vec<TreeChange>,
    pub(super) large: Vec<LargeFile>,
    pub(super) unread: Vec<PathBuf>,
    pub(super) before: FileEvidence,
    pub(super) evidence: Option<FileEvidence>,
    pub(super) digests: HashMap<GitObjectId, (String, u64)>,
}

/// The changes within the session's subtree and line counts for its changed clones.
#[derive(Serialize, Deserialize)]
pub(in crate::checkpoints) struct Report {
    pub(super) reading: WindowReading,
    pub(super) counts: HashMap<ShadowId, u64>,
    pub(super) after_images: HashMap<FilesystemPath, AfterImage>,
}

impl WindowRecorder {
    /// Read the captured blobs in bounded batches. Never take the first
    /// observation of the command's result from a later editor's save.
    pub(super) async fn after_digests(
        &self,
        place: Option<&Place>,
        objects: &CapturedCommit,
        changes: &[TreeChange],
    ) -> io::Result<HashMap<GitObjectId, (String, u64)>> {
        let ids: HashSet<_> = changes.iter().filter_map(after_file).cloned().collect();
        self.captures
            .read_before_images(place, objects, ids.into_iter().collect())
            .await
            .map_err(io::Error::other)?
            .digests(self.packing.folder_work(), |digest, bytes| {
                (digest, bytes.len() as u64)
            })
            .await
    }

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
        let data = CaptureRoot::Native(self.data_folder.clone());
        let source = inspection.source.clone();
        // Move one set of evidence through checkout verification and the
        // blocking worker. Both the command close and recovery wait on it.
        let inspection = Box::new(inspection);
        source
            .read_checked(self.packing.git(), async {
                self.packing
                    .folder_work()
                    .run_blocking(move || inspection.read(&data))
                    .await?
            })
            .await
    }
}

impl Inspection {
    /// Inspect only while the data folder still matches the original selection.
    /// Fail on a displaced root, unreadable checkout or changed guest mount.
    pub(in crate::checkpoints) fn read(self, data: &CaptureRoot) -> io::Result<Report> {
        data.verify()?;
        let report = self.read_files(data)?;
        data.verify()?;
        Ok(report)
    }

    // Use the checkout's own path rules even for names that resemble separators elsewhere.
    fn read_files(self, data: &CaptureRoot) -> io::Result<Report> {
        let files = ShadowFiles {
            data,
            session: self.session,
            volumes: &self.volumes,
        };
        let checkout = self.source.checkout_root;
        let mut remaining_bytes = SHADOW_EVIDENCE_BYTES;
        let linked = self
            .linked
            .into_iter()
            .map(|shadow| {
                let Ok(relative) = Path::new(shadow.path.as_str()).strip_prefix(&checkout) else {
                    return (shadow, ShadowComparison::Unverified);
                };
                // A chmod can leave all the other facts unchanged in the same clock tick.
                if let Some(ClosingObservation {
                    image: AfterImage::Large { mode, .. },
                    ..
                }) = self.first.get(&shadow.path)
                    && self
                        .before
                        .mode(shadow.path.as_str())
                        .is_some_and(|old| old != *mode)
                {
                    return (shadow, ShadowComparison::Changed);
                }
                let current =
                    open_regular_file(&checkout, relative).and_then(|entry| match entry {
                        RegularFileOpen::Gone => Ok(None),
                        RegularFileOpen::Opened(file) => file_facts_of(&file).map(Some),
                        RegularFileOpen::Link | RegularFileOpen::SpecialFile => Err(
                            io::Error::other("The large file is no longer a regular file"),
                        ),
                    });
                let now = match current {
                    Ok(facts) => facts,
                    Err(error) => {
                        tracing::warn!(
                            error = &error as &(dyn Error + 'static),
                            "a shadow's current file facts could not be read"
                        );
                        return (shadow, ShadowComparison::Unverified);
                    }
                };
                let comparison = match compare_shadow(&shadow, now) {
                    ShadowComparison::Changed => ShadowComparison::Changed,
                    ShadowComparison::Unchanged if !FILE_CHANGE_TIMES_MAY_MISS_WRITES => {
                        ShadowComparison::Unchanged
                    }
                    ShadowComparison::Unchanged | ShadowComparison::Unverified => {
                        compare_shadow_prefix(&shadow, &files, &checkout, &mut remaining_bytes)
                            .unwrap_or_else(|error| {
                                tracing::warn!(
                                    error = &error as &(dyn Error + 'static),
                                    "a shadow's byte evidence could not be read"
                                );
                                ShadowComparison::Unverified
                            })
                    }
                };
                (shadow, comparison)
            })
            .collect::<Vec<(Shadow, ShadowComparison)>>();
        // Only form path sets on the checkout's own filesystem. A Windows host
        // would otherwise merge Linux names containing literal backslashes.
        let absent_before = self.absent_before.into_iter().collect();
        let turn_exclusions: HashSet<_> = self.turn_exclusions.into_iter().collect();
        let omitted: Vec<_> = self
            .large
            .iter()
            .map(|file| &file.path)
            .chain(&self.unread)
            .chain(&turn_exclusions)
            .cloned()
            .collect();
        let mut reading = read_window_changes(&WindowChanges {
            checkout_real_path: &checkout,
            linked_shadows: &linked,
            absent_before: &absent_before,
            changes: &self.changes,
            after_left_out: &omitted,
        });
        // Known paths already have a closing observation. Never replace it with a later save.
        reading.fresh_shadows.retain(|relative| {
            !checkout_path(None, &checkout, relative)
                .is_some_and(|path| self.first.contains_key(&path))
        });
        if let Some(evidence) = &self.evidence {
            reading.has_unverified_paths |= self.before.has_unrecorded_changes(
                evidence,
                reading.versions.iter().map(|version| version.path.as_str()),
            );
        }
        let root = self.source.execution_root;
        if root != checkout {
            reading
                .versions
                .retain(|version| Path::new(version.path.as_str()).starts_with(&root));
        }
        // Forks compare with an immutable commit. The destination's
        // after-images can only be established once Git has created it.
        let Some(evidence) = self.evidence else {
            for version in &mut reading.versions {
                let path = version.path.as_str();
                let relative = Path::new(path)
                    .strip_prefix(&checkout)
                    .map_err(io::Error::other)?;
                if self.before.is_large(path) {
                    version.content = PlannedContent::NotKept(NotKeptReason::TooLarge);
                } else if self.before.excludes(path)
                    || relative
                        .ancestors()
                        .any(|part| turn_exclusions.contains(part))
                {
                    version.content = PlannedContent::NotKept(NotKeptReason::Failed);
                }
            }
            return Ok(Report {
                reading,
                counts: HashMap::new(),
                after_images: HashMap::new(),
            });
        };
        // A provider-only turn has no opening clones. Equal size and mode cannot prove
        // an omitted file was untouched, even when Git reports no change at all.
        let mut skipped = HashSet::new();
        for version in &mut reading.versions {
            let path = version.path.as_str();
            if let Ok(relative) = Path::new(path).strip_prefix(&checkout)
                && relative
                    .ancestors()
                    .any(|part| turn_exclusions.contains(part))
            {
                if self.before.is_large(path) || evidence.is_large(path) {
                    version.content = PlannedContent::NotKept(NotKeptReason::TooLarge);
                    skipped.insert(version.path.clone());
                } else {
                    reading.has_unverified_paths = true;
                }
            }
        }
        // A change in ignore rules can expose a pre-existing file as
        // "added". Neither that nor a vanished embedded repo is evidence
        // of what stood there when the command began.
        let listed = reading.versions.len();
        reading.versions.retain(|version| {
            let path = version.path.as_str();
            !self.before.excludes(path) && !evidence.excludes(path)
        });
        reading.has_unverified_paths |= listed != reading.versions.len();
        let mut after_images = read_images(
            &checkout,
            reading
                .versions
                .iter()
                .filter(|version| !skipped.contains(&version.path))
                .map(|version| version.path.clone()),
        );
        // A large file also appears as a deletion if the index held an
        // earlier small blob. Its own capture facts take precedence.
        let large: HashMap<_, _> = self
            .large
            .iter()
            .map(|file| (file.path.as_path(), &file.facts))
            .collect();
        let unread: HashSet<_> = self.unread.iter().map(PathBuf::as_path).collect();
        let changes: HashMap<_, _> = self
            .changes
            .iter()
            .map(|change| (change.path(), change))
            .collect();
        reading.has_unverified_paths |= !unread.is_empty();
        // A file can revert to its opening state during Git's scan and leave no
        // version. An earlier observation that disagrees still invalidates coverage.
        for (path, first) in &self.first {
            if !after_images.contains_key(path) {
                let relative = Path::new(path.as_str())
                    .strip_prefix(&checkout)
                    .map_err(io::Error::other)?;
                let agrees = match &first.image {
                    AfterImage::Gone => evidence.missing(path.as_str()),
                    AfterImage::Large { facts, mode, .. } => {
                        large.get(relative).copied() == Some(facts)
                            && evidence.mode(path.as_str()) == Some(*mode)
                    }
                    AfterImage::Regular { .. }
                    | AfterImage::RestoredPatch
                    | AfterImage::Unverified => false,
                };
                if !agrees || read_path(&checkout, path) != first.image {
                    reading.has_unverified_paths = true;
                    reading.retired_shadows.extend(first.result);
                }
            }
        }
        for (path, image) in &mut after_images {
            let relative = Path::new(path.as_str())
                .strip_prefix(&checkout)
                .map_err(io::Error::other)?;
            let verified = if unread.contains(relative)
                || self
                    .first
                    .get(path)
                    .is_some_and(|first| first.image != *image)
            {
                false
            } else if let Some(expected) = large.get(relative) {
                matches!(&*image, AfterImage::Large { facts, mode, .. }
                    if facts == *expected && evidence.mode(path.as_str()) == Some(*mode))
            } else {
                match (changes.get(relative), &*image) {
                    (Some(TreeChange::Deleted { .. }), AfterImage::Gone) => true,
                    (_, AfterImage::Gone) => evidence.missing(path.as_str()),
                    (Some(change), AfterImage::Regular { digest, mode }) => after_file(change)
                        .and_then(|object| self.digests.get(object))
                        .is_some_and(|(expected, size)| {
                            digest == expected
                                && evidence.permissions(path.as_str(), *size, digest) == Some(*mode)
                        }),
                    _ => false,
                }
            };
            if !verified {
                *image = AfterImage::Unverified;
                reading.has_unverified_paths = true;
                reading
                    .retired_shadows
                    .extend(self.first.get(path).and_then(|first| first.result));
            }
        }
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
        let counts = linked
            .iter()
            .filter(|(shadow, _)| {
                matches!(shadow.content, ShadowContent::Cloned { .. })
                    && changed.contains(&shadow.shadow_id)
            })
            .filter_map(|(shadow, _)| {
                match files.open(shadow).and_then(|file| {
                    let lines = copy_counting_lines(&file, &mut io::sink())?;
                    file.verify()?;
                    Ok(lines)
                }) {
                    Ok(lines) => Some((shadow.shadow_id, lines)),
                    Err(error) => {
                        tracing::warn!(
                            error = &error as &(dyn Error + 'static),
                            "the preview could not count a clone's lines"
                        );
                        None
                    }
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
