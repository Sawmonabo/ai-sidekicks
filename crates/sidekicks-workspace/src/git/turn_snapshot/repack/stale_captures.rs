//! What a sweep packs again in a capture folder beyond each capture's own pack: the trees of
//! captures whose base no ref reaches, the captures whose own pack failed, packed on their base's
//! tree as their pack would have, and the folder's loose objects.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::budget::run_blocking;

use super::answers::{read_loose_points, read_object_ids, read_object_types};
use super::gone_objects::Pack;
use super::ref_state::read_ref_state;
use super::storage::SweepStorage;
use super::{
    BaseReach, CapturePacking, CapturedCommit, PACK_SIZE_LIMIT_PIN, PATH_WALK_PIN, PackingError,
    SnapshotPoint, log_base_lost, pack_name_base,
};
use crate::git::cat_file::{ObjectType, object_lines};
use crate::git::process::GitCall;
use crate::git::turn_snapshot::capture::CORE_FSYNC_PIN;
use crate::git::turn_snapshot::capture_folder::{CaptureFolder, in_git_folder};
use crate::git::turn_snapshot::capture_steps::{UNRESOLVED_NAME_EXIT_CODE, joined};
use crate::git::turn_snapshot::diagnostics::CaptureDiagnostic;
use crate::git::turn_snapshot::refs::USE_REPLACE_REFS_PIN;

/// Bounds Git object lookups even with SHA-256 ids and a tree and parent per commit.
pub(super) const BATCH: usize = 4096;

/// The durable captures outside the run refs for one owner and repository.
#[derive(serde::Serialize, serde::Deserialize, Default)]
pub struct SweepPoints {
    /// Command captures on this mount lineage and repository.
    pub points: Vec<SnapshotPoint>,
    /// Every command commit the session's windows name, for reclaim across spellings.
    pub kept_commits: Vec<GitObjectId>,
    /// Command captures whose repository spelling no longer resolves.
    pub unplaced_points: Vec<SnapshotPoint>,
    /// Ref-less canceled waves of this workflow run.
    pub wave_trees: Vec<GitObjectId>,
}

pub(super) enum LoosePass<'a> {
    Sweep {
        cutoff: SystemTime,
        recorded: &'a SweepPoints,
    },
    Retry {
        recorded: Option<&'a SweepPoints>,
        point: Option<&'a SnapshotPoint>,
    },
}

impl SweepPoints {
    // A ref or window can land after an overlapping sweep has already packed its commit.
    // Remember a fixed-size stamp of both inputs, and distrust coarse timestamps.
    pub(super) async fn fingerprint(
        &self,
        folder: &Path,
        read_at: SystemTime,
    ) -> Result<Option<[u8; 32]>, PackingError> {
        let path = folder.to_owned();
        let refs = joined(run_blocking(move || read_ref_state(&path)).await)
            .map_err(PackingError::Folder)?;
        if refs.has_entry_near(read_at) {
            return Ok(None);
        }
        let data = serde_json::to_vec(&(refs, self))
            .map_err(|error| PackingError::Folder(std::io::Error::other(error)))?;
        Ok(Some(Sha256::digest(data).into()))
    }
}

/// One outstanding pack per folder can be retried directly. Multiple failures use the loose
/// commits themselves, including captures without refs, so the record never grows with retries.
#[derive(Clone)]
pub(super) struct FailedPacks {
    pub(super) capture_folder: CaptureFolder,
    single: Option<SnapshotPoint>,
}

impl CapturePacking {
    // Under the folder hold, before a purge can remove the folder and forget its failures.
    pub(super) fn keep_failed_pack(&self, captured: &CapturedCommit, _hold: &KeyHold<'_, PathBuf>) {
        let point = captured.point();
        let folder = captured.capture_folder.folder();
        let mut failures = lock(&self.failed_packs);
        let failed = failures
            .entry(folder.to_owned())
            .and_modify(|failed| {
                if failed.single.as_ref() != Some(&point) {
                    failed.single = None;
                }
            })
            .or_insert_with(|| FailedPacks {
                capture_folder: captured.capture_folder.clone(),
                single: Some(point),
            });
        // A fold can see loose commits only. After coalescing, wait for the sweep's
        // complete recorded points in case another fold already packed one of them.
        if failed.single.is_none() {
            lock(&self.swept_folders).remove(folder);
        }
    }

    // Use the same durable roots for ordinary recovery and recovery around a shared object.
    pub(super) async fn sweep_points(
        &self,
        place: Option<&Place>,
        folder: &Path,
        recorded: &SweepPoints,
        hold: &KeyHold<'_, PathBuf>,
    ) -> Result<Vec<SnapshotPoint>, PackingError> {
        let mut points = self.read_capture_points(place, folder, hold).await?;
        points.extend_from_slice(&recorded.points);
        points.extend(
            self.read_points_held(place, folder, &recorded.unplaced_points, hold)
                .await?,
        );
        Ok(points)
    }

    // A shared name rules out pruning the folder or trusting a complete capture.
    // Preserve independent objects first, including borrowed ones not yet in this store.
    pub(super) async fn select_loose(
        &self,
        place: Option<&Place>,
        capture: &CaptureFolder,
        storage: &Arc<SweepStorage>,
        pass: LoosePass<'_>,
        hold: &KeyHold<'_, PathBuf>,
    ) -> Result<Vec<GitObjectId>, PackingError> {
        let (cutoff, recorded, single) = match pass {
            LoosePass::Sweep { cutoff, recorded } => (Some(cutoff), Some(recorded), None),
            LoosePass::Retry { recorded, point } => (None, recorded, point),
        };
        let selected = Arc::clone(storage);
        let loose = joined(
            self.folder_work
                .run_blocking(move || selected.loose_objects(cutoff))
                .await,
        )
        .map_err(PackingError::Folder)?;
        if loose.shared.is_empty() {
            return Ok(loose.isolated);
        }
        let folder = storage.folder();
        lock(&self.swept_folders).remove(folder);
        if !loose.isolated.is_empty() {
            self.pack_listed_objects(place, storage, &loose.isolated)
                .await?;
        }
        let empty = SweepPoints::default();
        let recorded = recorded.unwrap_or(&empty);
        let mut points = self.sweep_points(place, folder, recorded, hold).await?;
        points.extend(
            self.loose_commits(place, folder, &loose.isolated, hold)
                .await?,
        );
        if let Some(point) = single
            && !points.iter().any(|other| other.commit == point.commit)
        {
            points.push(point.clone());
        }
        points.retain(|point| {
            !loose.shared.contains(&point.commit)
                && !loose.shared.contains(&point.tree)
                && point
                    .base
                    .as_ref()
                    .is_none_or(|base| !loose.shared.contains(base))
        });
        let packable = self.read_failed_points(place, capture, points).await?;
        let mut points: Vec<_> = packable.iter().collect();
        if let Some((_, common)) = capture.binding() {
            let reach = self
                .read_base_reach(place, folder, common, &packable, hold)
                .await?;
            let trees = unreached_trees(&packable, &reach, recorded)
                .filter(|tree| !loose.shared.contains(*tree))
                .collect::<Vec<_>>();
            if !trees.is_empty() {
                let revisions = self
                    .unreached_revisions(place, capture, common, &trees)
                    .await?;
                if !revisions.is_empty() {
                    self.pack_present_objects(
                        place,
                        capture,
                        revisions,
                        Pack::Missing {
                            excluded: &loose.shared,
                        },
                        storage,
                    )
                    .await?;
                }
                points.retain(|point| {
                    point
                        .base
                        .as_ref()
                        .is_none_or(|base| reach.reached.contains(base))
                });
            }
        }
        self.pack_stale_points(place, capture, &points, Some(&loose.shared), storage, hold)
            .await?;
        storage.confirm().await?;
        Err(PackingError::Folder(super::storage::shared_object()))
    }

    // Every retry runs before any reclaim or fold can pack a loose commit on its own.
    // Keep the record on error or cancellation. No other pack can register under this hold.
    pub(super) async fn pack_failed_captures(
        &self,
        place: Option<&Place>,
        storage: &Arc<SweepStorage>,
        recorded: Option<&SweepPoints>,
        hold: &KeyHold<'_, PathBuf>,
    ) -> Result<(), PackingError> {
        let folder = storage.folder();
        let Some(failed) = lock(&self.failed_packs).get(folder).cloned() else {
            return Ok(());
        };
        storage.confirm().await?;
        let capture = &failed.capture_folder;
        let loose = self
            .select_loose(
                place,
                capture,
                storage,
                LoosePass::Retry {
                    recorded,
                    point: failed.single.as_ref(),
                },
                hold,
            )
            .await?;
        let points = if let Some(point) = failed.single {
            vec![point]
        } else {
            // Coalescing revokes background folds until a sweep holds the original store.
            self.loose_commits(place, folder, &loose, hold).await?
        };
        let packable = self.read_failed_points(place, capture, points).await?;
        if !packable.is_empty() {
            let points: Vec<_> = packable.iter().collect();
            self.pack_stale_points(place, capture, &points, None, storage, hold)
                .await?;
            let commits: Vec<_> = packable.into_iter().map(|point| point.commit).collect();
            self.pack_listed_objects(place, storage, &commits).await?;
            self.prune_packed(place, storage).await?;
        }
        storage.confirm().await?;
        lock(&self.failed_packs).remove(folder);
        Ok(())
    }

    // Limit both the request and the response even for a folder with many failed packs.
    // Only checks of borrowed trees and their bases attach the repository.
    pub(super) async fn object_types(
        &self,
        place: Option<&Place>,
        folder: &Path,
        capture: Option<&CaptureFolder>,
        ids: &[&GitObjectId],
    ) -> Result<Vec<Option<ObjectType>>, PackingError> {
        let mut types = Vec::with_capacity(ids.len());
        for batch in ids.chunks(BATCH) {
            let arguments = in_git_folder(
                folder,
                &[&USE_REPLACE_REFS_PIN],
                &["cat-file", "--batch-check"],
            );
            let mut call = GitCall::read(arguments).with_input(object_lines(batch.iter().copied()));
            if let Some(capture) = capture {
                for (name, value) in capture.write_environment() {
                    call = call.with_environment(name, value);
                }
            }
            let output = self.git.run(place, call).await?;
            types.extend(read_object_types(&output.stdout, batch)?);
        }
        Ok(types)
    }

    // A failed capture may have borrowed its entire tree. Its commit can be the only loose
    // object and a command or workflow tree need not have a ref. Read its own header without
    // walking into parents that may only exist in the repository, or may already be gone.
    pub(super) async fn loose_commits(
        &self,
        place: Option<&Place>,
        folder: &Path,
        loose: &[GitObjectId],
        _hold: &KeyHold<'_, PathBuf>,
    ) -> Result<Vec<SnapshotPoint>, PackingError> {
        let mut points = Vec::new();
        for batch in loose.chunks(BATCH) {
            let ids: Vec<_> = batch.iter().collect();
            let presence = self.object_types(place, folder, None, &ids).await?;
            let commits: Vec<_> = ids
                .into_iter()
                .zip(presence)
                .filter_map(|(id, kind)| (kind == Some(ObjectType::Commit)).then_some(id))
                .collect();
            if commits.is_empty() {
                continue;
            }
            let arguments = in_git_folder(
                folder,
                &[&USE_REPLACE_REFS_PIN],
                &[
                    "log",
                    "--no-walk=unsorted",
                    "--stdin",
                    "--no-patch",
                    "--no-show-signature",
                    "--no-notes",
                    "--no-decorate",
                    "--format=%H %T %P%x00",
                ],
            );
            let call = GitCall::read(arguments).with_input(object_lines(commits.iter().copied()));
            let output = self.git.run(place, call).await?;
            points.extend(read_loose_points(&output.stdout, &commits)?);
        }
        Ok(points)
    }

    // A tree gone from both stores is logged and forgotten. A missing base or one that
    // names no commit leaves nothing out of the pack.
    pub(super) async fn read_failed_points(
        &self,
        place: Option<&Place>,
        capture: &CaptureFolder,
        points: Vec<SnapshotPoint>,
    ) -> Result<Vec<SnapshotPoint>, PackingError> {
        let mut packable = Vec::new();
        let mut gone = Vec::new();
        let ids: Vec<_> = points
            .iter()
            .flat_map(|point| std::iter::once(&point.tree).chain(point.base.as_ref()))
            .collect();
        let mut presence = self
            .object_types(place, capture.folder(), Some(capture), &ids)
            .await?
            .into_iter();
        for mut point in points {
            let tree = presence.next().flatten();
            if let Some(base) = &point.base {
                let kind = presence.next().flatten();
                if kind != Some(ObjectType::Commit) {
                    log_base_lost(
                        capture.folder(),
                        base,
                        kind.map(|object| object.to_string()),
                    );
                    point.base = None;
                }
            }
            if tree_present(tree)? {
                packable.push(point);
            } else {
                gone.push(point.tree);
            }
        }
        if !gone.is_empty() {
            CaptureDiagnostic::ObjectsGone {
                capture_folder: capture.folder().to_owned(),
                objects: gone,
            }
            .warn();
        }
        Ok(packable)
    }

    // Each of `points` whose commit the capture folder `folder` holds, the folder read alone, for
    // points whose recorded repository no longer says which folder holds them. Fails as git's read
    // does.
    pub(super) async fn read_points_held(
        &self,
        place: Option<&Place>,
        folder: &Path,
        points: &[SnapshotPoint],
        _hold: &KeyHold<'_, PathBuf>,
    ) -> Result<Vec<SnapshotPoint>, PackingError> {
        if points.is_empty() {
            return Ok(Vec::new());
        }
        let commits: Vec<&GitObjectId> = points.iter().map(|point| &point.commit).collect();
        let presence = self.object_types(place, folder, None, &commits).await?;
        Ok(points
            .iter()
            .zip(presence)
            .filter(|(_point, presence)| *presence == Some(ObjectType::Commit))
            .map(|(point, _presence)| point.clone())
            .collect())
    }

    // The distinct bases of `points` by whether a ref of the repository reaches each; a base gone
    // or naming no commit is logged and counted as unreached.
    pub(super) async fn read_base_reach(
        &self,
        place: Option<&Place>,
        folder: &Path,
        common_folder: &Path,
        points: &[SnapshotPoint],
        _hold: &KeyHold<'_, PathBuf>,
    ) -> Result<BaseReach, PackingError> {
        let mut bases: Vec<&GitObjectId> = points
            .iter()
            .filter_map(|point| point.base.as_ref())
            .collect();
        bases.sort_unstable();
        bases.dedup();
        if bases.is_empty() {
            return Ok(BaseReach::default());
        }
        let presence = self
            .object_types(place, common_folder, None, &bases)
            .await?;
        let mut reach = BaseReach::default();
        let mut commits = Vec::new();
        for (base, presence) in bases.into_iter().zip(presence) {
            match presence {
                Some(ObjectType::Commit) => commits.push(base),
                None => {
                    log_base_lost(folder, base, None);
                    reach.unreached.insert(base.clone());
                }
                Some(found_type) => {
                    log_base_lost(folder, base, Some(found_type.to_string()));
                    reach.unreached.insert(base.clone());
                }
            }
        }
        if commits.is_empty() {
            return Ok(reach);
        }
        // One walk for every base: what it prints no ref reaches, a base among the rest.
        let arguments = in_git_folder(
            common_folder,
            &[],
            &["rev-list", "--stdin", "--not", "--all"],
        );
        let call = GitCall::read(arguments).with_input(object_lines(commits.iter().copied()));
        let output = self.git.run(place, call).await?;
        let unreached: HashSet<GitObjectId> = read_object_ids(&output.stdout, "rev-list")?
            .into_iter()
            .collect();
        for base in commits {
            if unreached.contains(base) {
                reach.unreached.insert(base.clone());
            } else {
                reach.reached.insert(base.clone());
            }
        }
        Ok(reach)
    }

    // Keep trees the repository no longer reaches, less its current HEAD tree.
    pub(super) async fn unreached_revisions(
        &self,
        place: Option<&Place>,
        capture_folder: &CaptureFolder,
        common_folder: &Path,
        trees: &[&GitObjectId],
    ) -> Result<Vec<u8>, PackingError> {
        let mut revisions = String::new();
        let types = self
            .object_types(place, capture_folder.folder(), Some(capture_folder), trees)
            .await?;
        let mut gone = Vec::new();
        for (tree, kind) in trees.iter().copied().zip(types) {
            if tree_present(kind)? {
                revisions.push_str(tree.as_str());
                revisions.push('\n');
            } else {
                gone.push(tree.clone());
            }
        }
        if !gone.is_empty() {
            CaptureDiagnostic::ObjectsGone {
                capture_folder: capture_folder.folder().to_owned(),
                objects: gone,
            }
            .warn();
        }
        if revisions.is_empty() {
            return Ok(Vec::new());
        }
        let arguments = in_git_folder(
            common_folder,
            &[],
            &["rev-parse", "--verify", "-q", "HEAD^{tree}"],
        );
        // An unborn `HEAD` has no tree, so nothing is left out.
        match self.git.run(place, GitCall::read(arguments)).await {
            Ok(output) => {
                let head_tree =
                    GitObjectId::new(String::from_utf8_lossy(&output.stdout).trim().to_owned())
                        .ok_or(PackingError::UnreadableAnswer {
                            command: "rev-parse",
                            reason: "the HEAD tree is not an object id",
                        })?;
                revisions.push('^');
                revisions.push_str(head_tree.as_str());
                revisions.push('\n');
            }
            Err(unresolved) if unresolved.exit_code() == Some(UNRESOLVED_NAME_EXIT_CODE) => {}
            Err(failure) => return Err(failure.into()),
        }
        Ok(revisions.into_bytes())
    }

    // Packs, as each capture's own pack would have, the trees of `points` less what the tree of
    // the base each stands on holds, one pack per base, the repository attached. The negative is
    // the base's tree, never its commit, which leaves nothing out of a tree.
    pub(super) async fn pack_stale_points(
        &self,
        place: Option<&Place>,
        capture_folder: &CaptureFolder,
        points: &[&SnapshotPoint],
        verify_excluding: Option<&HashSet<GitObjectId>>,
        storage: &Arc<SweepStorage>,
        hold: &KeyHold<'_, PathBuf>,
    ) -> Result<(), PackingError> {
        let mut trees_by_base: HashMap<Option<&GitObjectId>, Vec<&GitObjectId>> = HashMap::new();
        for point in points {
            trees_by_base
                .entry(point.base.as_ref())
                .or_default()
                .push(&point.tree);
        }
        for (base, trees) in trees_by_base {
            let mut revisions = String::new();
            for tree in trees {
                revisions.push_str(tree.as_str());
                revisions.push('\n');
            }
            if let Some(base) = base {
                revisions.push('^');
                revisions.push_str(base.as_str());
                revisions.push_str("^{tree}\n");
            }
            if let Some(excluded) = verify_excluding {
                self.pack_present_objects(
                    place,
                    capture_folder,
                    revisions.into_bytes(),
                    Pack::Missing { excluded },
                    storage,
                )
                .await?;
            } else {
                self.pack_revisions(place, capture_folder, revisions.into_bytes(), storage, hold)
                    .await?;
            }
        }
        Ok(())
    }

    // Packs the folder's own `objects` not yet in a pack, nothing attached, so an id the folder
    // lacks fails the pack. Only a complete pass may then prune loose copies.
    pub(super) async fn pack_listed_objects(
        &self,
        place: Option<&Place>,
        storage: &Arc<SweepStorage>,
        objects: &[GitObjectId],
    ) -> Result<(), PackingError> {
        let folder = storage.folder();
        // `--incremental` leaves out what the passes above packed; nothing is borrowed here.
        let mut arguments = in_git_folder(
            folder,
            &[
                &CORE_FSYNC_PIN,
                &PACK_SIZE_LIMIT_PIN,
                &PATH_WALK_PIN,
                &USE_REPLACE_REFS_PIN,
            ],
            &["pack-objects", "-q", "--incremental", "--non-empty"],
        );
        arguments.push(pack_name_base(folder));
        let call = GitCall::read(arguments).with_input(storage.pack_input(objects.to_vec()).await?);
        self.git.run(place, call).await?;
        storage.confirm().await
    }
}

pub(super) fn unreached_trees<'a>(
    points: &'a [SnapshotPoint],
    reach: &'a BaseReach,
    recorded: &'a SweepPoints,
) -> impl Iterator<Item = &'a GitObjectId> {
    points
        .iter()
        .filter(|point| {
            point
                .base
                .as_ref()
                .is_some_and(|base| reach.unreached.contains(base))
        })
        .map(|point| &point.tree)
        .chain(&recorded.wave_trees)
}

// A missing tree can be skipped. Any other object in its place is a malformed point.
fn tree_present(kind: Option<ObjectType>) -> Result<bool, PackingError> {
    match kind {
        None => Ok(false),
        Some(ObjectType::Tree) => Ok(true),
        Some(ObjectType::Blob | ObjectType::Tag | ObjectType::Commit) => {
            Err(PackingError::UnreadableAnswer {
                command: "cat-file",
                reason: "a capture does not name a tree",
            })
        }
    }
}
