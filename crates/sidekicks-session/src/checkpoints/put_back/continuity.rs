//! Verify the gap between consecutive large-file writes on the owning disk.
//! Matching source facts select candidate pairs. Independent clones still need
//! a full comparison, after the checkpoint reader has released its snapshot.

use std::error::Error;
use std::io;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::file_mode_of;
use sidekicks_std::file::same_contents;
use sidekicks_workspace::wsl::distribution_place;

use super::{
    AfterImage, COPIES_LOCK, CaptureRoot, CheckpointFiles, CopyHold, FileAction, FilePlan,
    PutBackError, Shadow, ShadowFiles, ShadowId,
};
use crate::checkpoints::distribution;
use crate::checkpoints::store::shadows::VolumeFolder;

/// A frozen plan retains both IDs in its session's shadow table. A preview
/// can send just the corresponding rows to the filesystem that owns them.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::checkpoints) struct ShadowLink<T> {
    pub(in crate::checkpoints) result: T,
    pub(in crate::checkpoints) next: T,
    pub(in crate::checkpoints) mode: u32,
}

/// Only the owning session's selected rows cross the preview stream.
#[derive(Serialize, Deserialize)]
pub(in crate::checkpoints) struct LinkCheck {
    session: SessionId,
    volumes: Vec<VolumeFolder>,
    pairs: Vec<ShadowLink<Shadow>>,
}

impl LinkCheck {
    pub(in crate::checkpoints) fn read(self, data: &CaptureRoot) -> io::Result<Vec<bool>> {
        data.verify()?;
        let files = ShadowFiles {
            data,
            session: self.session,
            volumes: &self.volumes,
        };
        let checked = self.pairs.iter().map(|pair| pair.matches(files)).collect();
        data.verify()?;
        Ok(checked)
    }
}

impl ShadowLink<ShadowId> {
    fn resolve(&self, plan: &FilePlan) -> io::Result<ShadowLink<Shadow>> {
        Ok(ShadowLink {
            result: plan.shadow(self.result)?.clone(),
            next: plan.shadow(self.next)?.clone(),
            mode: self.mode,
        })
    }
}

impl ShadowLink<Shadow> {
    fn matches(&self, files: ShadowFiles<'_>) -> bool {
        self.compare(files).unwrap_or_else(|error| {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "Could not compare saved command results"
            );
            false
        })
    }

    fn compare(&self, files: ShadowFiles<'_>) -> io::Result<bool> {
        let result = files.open(&self.result)?;
        let next = files.open(&self.next)?;
        let same_mode = || {
            Ok::<_, io::Error>(
                file_mode_of(&result.file)? == self.mode && file_mode_of(&next.file)? == self.mode,
            )
        };
        if !same_mode()? || !same_contents(&result.file, &next.file)? {
            return Ok(false);
        }
        result.verify()?;
        next.verify()?;
        same_mode()
    }
}

impl FilePlan {
    // Require the chain for admission and each fresh replacement. Returning
    // an unpublished original uses the stage's own proof instead.
    pub(super) fn matches_links(&self, data: &CaptureRoot, path: &FilesystemPath) -> bool {
        let files = ShadowFiles {
            data,
            session: self.session_id,
            volumes: &self.volumes,
        };
        self.links.get(path).is_none_or(|links| {
            links
                .iter()
                .all(|link| link.resolve(self).is_ok_and(|pair| pair.matches(files)))
        })
    }
}

impl CheckpointFiles {
    /// Counts and fork candidates must exclude any broken link too. A failed
    /// comparison can withdraw a path, never revive a withheld after-image.
    pub(super) async fn check_links(
        &self,
        mut plan: FilePlan,
        copies: Option<CopyHold>,
    ) -> Result<FilePlan, PutBackError> {
        if plan.links.is_empty() {
            return Ok(plan);
        }
        let copies = match copies {
            Some(hold) => hold,
            None => Arc::new(COPIES_LOCK.read(plan.session_id).await),
        };
        let mut paths = Vec::new();
        let mut pairs = Vec::new();
        for stored in &plan.versions {
            let path = &stored.version.path;
            let Some(links) = plan.links.get(path) else {
                continue;
            };
            if !matches!(plan.action(&stored.version), FileAction::Restore(_)) {
                continue;
            }
            for link in links {
                let Ok(pair) = link.resolve(&plan) else {
                    plan.after_images
                        .insert(path.clone(), AfterImage::Unverified);
                    break;
                };
                paths.push(path.clone());
                pairs.push(pair);
            }
        }
        if pairs.is_empty() {
            return Ok(plan);
        }
        let check = LinkCheck {
            session: plan.session_id,
            volumes: plan.volumes.clone(),
            pairs,
        };
        let checked = if let Some(place) = distribution_place(plan.place.as_ref()) {
            let git = self.turn_capture.snapshots().packing().git();
            distribution::compare_links(git, place, &check).await?
        } else {
            let data = self.capture_root();
            self.folder_work
                .run_blocking(move || {
                    let _hold = copies;
                    check.read(&data)
                })
                .await??
        };
        if checked.len() != paths.len() {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        for (path, agrees) in paths.into_iter().zip(checked) {
            if !agrees {
                plan.after_images.insert(path, AfterImage::Unverified);
            }
        }
        Ok(plan)
    }
}
