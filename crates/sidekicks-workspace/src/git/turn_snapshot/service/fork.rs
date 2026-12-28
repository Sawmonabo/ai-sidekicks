//! Transfer only the selected captures into the fork's private object store.
//! A copied commit keeps its tree, exclusions and base. The destination's
//! new ref and original checkout binding belong solely to the new session.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_platforms::wsl;

use super::TurnSnapshotService;
use crate::git::turn_snapshot::capture::CheckoutCaptureInput;
use crate::git::turn_snapshot::command_capture::CommandCaptureService;
use crate::git::turn_snapshot::distribution::Capture;
use crate::git::turn_snapshot::held_checkout::hold_checkout;
use crate::git::turn_snapshot::refs::{
    RunSnapshotPoint, build_session_start_ref, build_snapshot_ref,
};
use crate::wsl::distribution_place;

/// Selected turn openings and the command captures kept by their checkpoints.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub struct ForkBatch {
    /// Whether to include the original start of the inherited conversation.
    pub start: bool,
    /// The original turn and the run that inherits it, at the same epoch and ordinal.
    pub turns: Vec<(RunSnapshotPoint, RunId)>,
    /// The private command commits with their corresponding repository bases.
    pub commands: Vec<(GitObjectId, Option<GitObjectId>)>,
}

impl ForkBatch {
    fn selected_turns(&self) -> impl Iterator<Item = (RunSnapshotPoint, RunSnapshotPoint)> {
        self.turns.iter().filter_map(|&(point, run_id)| {
            let RunSnapshotPoint::Turn { epoch, ordinal, .. } = point else {
                return None;
            };
            Some((
                point,
                RunSnapshotPoint::Turn {
                    run_id,
                    epoch,
                    ordinal,
                },
            ))
        })
    }
}

impl TurnSnapshotService {
    /// The caller holds both owners through transfer and the child through publication.
    /// Return only the new turn refs actually published and verified in the fork.
    /// Fail on a changed checkout, unreadable capture or failed publication.
    pub async fn copy_captures(
        &self,
        place: Option<&Place>,
        source: &CheckoutCaptureInput,
        target: &CheckoutCaptureInput,
        batch: ForkBatch,
    ) -> io::Result<Vec<RunSnapshotPoint>> {
        if let Some(distribution) = distribution_place(place) {
            let mut parent = source.clone();
            parent.owner_folder =
                wsl::data_relative(self.recorder.git.spawner(), &parent.owner_folder)?;
            let expected: Vec<_> = batch.selected_turns().map(|(_, turn)| turn).collect();
            let copied: Vec<RunSnapshotPoint> = self
                .recorder
                .request_capture(distribution, target, Capture::Fork(Box::new(parent), batch))
                .await?;
            // Missing source refs can skip entries but cannot add or reorder them.
            let mut selected = expected.into_iter();
            if !copied
                .iter()
                .all(|turn| selected.any(|point| point == *turn))
            {
                return Err(io::Error::other(
                    "The fork's copied turns did not match the selection",
                ));
            }
            return Ok(copied);
        }
        self.recorder
            .copy_captures(place, source, target, &batch)
            .await
    }
}

impl CommandCaptureService {
    /// Verify both admissions on their own disk. Never acquire a second checkout
    /// lock under the first. The fresh target is private until the birth commits.
    pub(in crate::git::turn_snapshot) async fn copy_captures(
        &self,
        place: Option<&Place>,
        source: &CheckoutCaptureInput,
        target: &CheckoutCaptureInput,
        batch: &ForkBatch,
    ) -> io::Result<Vec<RunSnapshotPoint>> {
        let lineage = source.lineage_id;
        let invalid = || io::Error::other("The fork's original checkout is unavailable");
        if target.lineage_id != lineage
            || source.owner_folder == target.owner_folder
            || source.source.common().is_none()
            || source.source.common() != target.source.common()
        {
            return Err(invalid());
        }
        let original = source
            .source
            .snapshot_binding(lineage)
            .ok_or_else(invalid)?;
        let binding = target
            .source
            .snapshot_binding(lineage)
            .ok_or_else(invalid)?;
        let held = hold_checkout(
            &self.git,
            place,
            &self.checkout_lock,
            &self.packing,
            &self.floor_reports,
            target,
        )
        .await
        .map_err(|failure| io::Error::other(format!("{failure:?}")))?;
        source.source.verify_bound(&self.git, place).await?;
        let parent = crate::git::turn_snapshot::capture_folder::CaptureFolder::open_existing(
            &self.packing,
            &source.owner_folder,
            &held.common_folder,
            lineage,
        )
        .await?;
        let Some(folder) = parent else {
            if batch.commands.is_empty() {
                return Ok(Vec::new());
            }
            return Err(invalid());
        };
        let _reading = self.packing.hold_capture_folder(folder.folder()).await;
        let checkout = crate::git::turn_snapshot::capture_steps::SnapshotCheckout {
            git: &self.git,
            place,
            capture_folder: &folder,
            root: &source.source.checkout_root,
        };
        let mut refs = Vec::new();
        let mut revisions = String::new();
        let names = batch
            .start
            .then(|| (build_session_start_ref(), build_session_start_ref(), None))
            .into_iter()
            .chain(batch.selected_turns().map(|(point, copied)| {
                (
                    build_snapshot_ref(&point),
                    build_snapshot_ref(&copied),
                    Some(copied),
                )
            }));
        for (original_name, new_name, turn) in names {
            let Some(id) = checkout
                .read_ref_if_present(&original_name)
                .await
                .map_err(io::Error::other)?
            else {
                continue;
            };
            if !checkout
                .matches_binding(&original_name, &id, &original)
                .await
                .map_err(io::Error::other)?
            {
                // A project can have moved away from an earlier turn's checkout.
                // Do not turn an ineligible snapshot into authority over this tree.
                continue;
            }
            let captured = self
                .snapshot(
                    place,
                    &folder,
                    checkout.root,
                    id.as_str(),
                    &mut HashSet::new(),
                )
                .await
                .map_err(io::Error::other)?;
            if captured.commit != id {
                return Err(invalid());
            }
            add_revision(&mut revisions, &id, captured.parent.as_ref());
            refs.push((new_name, id, turn));
        }
        for (command, base) in &batch.commands {
            add_revision(&mut revisions, command, base.as_ref());
        }
        if revisions.is_empty() {
            return Ok(Vec::new());
        }
        self.packing
            .pack_fork(place, &folder, &held.capture_folder, revisions.into_bytes())
            .await?;
        source.source.verify_bound(&self.git, place).await?;
        let destination = held.checkout(&self.git, place);
        let mut turns = Vec::new();
        for (name, id, turn) in refs {
            if destination
                .write_create_only_ref(&name, &id, Some(&binding))
                .await
                .map_err(io::Error::other)?
                .is_some()
                || !destination
                    .matches_binding(&name, &id, &binding)
                    .await
                    .map_err(io::Error::other)?
            {
                return Err(invalid());
            }
            turns.extend(turn);
        }
        held.recheck(&self.git, place, target)
            .await
            .map_err(io::Error::other)?;
        Ok(turns)
    }
}

fn add_revision(revisions: &mut String, commit: &GitObjectId, base: Option<&GitObjectId>) {
    writeln!(revisions, "{}", commit.as_str()).expect("writing to a string");
    if let Some(base) = base {
        writeln!(revisions, "^{}", base.as_str()).expect("writing to a string");
    }
}
