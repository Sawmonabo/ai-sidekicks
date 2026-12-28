//! Restore a saved turn when a provider has unlogged work or a new fork
//! starts from a commit that lacks the selected turn's uncommitted files.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, named_params};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::SessionRestoreAlsoChanged;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{optional_text_column, text_column};
use sidekicks_workspace::git::turn_snapshot::refs::RunSnapshotPoint;
use sidekicks_workspace::git::turn_snapshot::retention::RunContextKey;
use sidekicks_workspace::git::turn_snapshot::service::recovery::TurnComparison;
use sidekicks_workspace::git::turn_snapshot::service::{
    TurnSnapshotCaptureInput, TurnSnapshotService,
};
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::working_folder::read_working_folder;

use super::close::{ImageUse, kept_content};
use super::inspection::Inspection;
use super::versions::checkout_path;
use super::{CaptureHold, CommandWindows};
use crate::checkpoints::after_images::{AfterImage, RecordedImage};
use crate::checkpoints::put_back::PutBackError;
use crate::checkpoints::schema::{CheckpointVersionContent, CheckpointVersionLeg, NotKeptReason};
use crate::checkpoints::store::files::{
    ACTIVE_WRITE, CopyHold, FilePlan, PENDING_PATHS, restore_source,
};
use crate::checkpoints::store::{
    Checkpoint, CheckpointVersion, CheckpointWrite, StoredCheckpointVersion, WriteHistory,
};
use crate::run::checkout::{RunCheckout, read_run_checkout};

#[derive(Default)]
struct RecoveryWriters {
    others: BTreeMap<SessionId, Vec<FilesystemPath>>,
    pending: Vec<FilesystemPath>,
    history: HashMap<FilesystemPath, Box<WriteHistory>>,
}

impl CommandWindows {
    /// Read a saved turn. Only an apply request holds the copies lock
    /// and keeps temporary images. A preview measures the same bytes.
    pub(in crate::checkpoints) async fn read_turn_plan(
        self: &Arc<Self>,
        point: &Checkpoint,
        snapshots: &Arc<TurnSnapshotService>,
        comparison: TurnComparison,
        copies: Option<CopyHold>,
    ) -> Result<FilePlan, PutBackError> {
        let recorder = &self.recorder;
        let hold = CaptureHold::session(
            &recorder.pool,
            recorder.data_folder.path(),
            point.session_id,
        )
        .await?;
        let windows = Arc::clone(self);
        let snapshots = Arc::clone(snapshots);
        let point = point.clone();
        recorder
            .packing
            .folder_work()
            .finish_capture(hold, async move {
                windows
                    .turn_plan(&point, &snapshots, comparison, copies)
                    .await
            })
            .await?
    }

    async fn turn_plan(
        &self,
        point: &Checkpoint,
        snapshots: &TurnSnapshotService,
        comparison: TurnComparison,
        copies: Option<CopyHold>,
    ) -> Result<FilePlan, PutBackError> {
        let session_id = point.session_id;
        let run_id = point.run_id;
        let recorder = &self.recorder;
        let (candidate, working) = recorder
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let working = read_working_folder(&snapshot, &session_id)?;
                let checkout = match read_run_checkout(&snapshot, RunContextKey::from(run_id))? {
                    Some(selected) => restore_source(&snapshot, &working, selected, false)?,
                    None => None,
                };
                Ok::<_, PutBackError>((checkout, working))
            })
            .await?;
        // Setup can rebind a run. Its current row only selects a candidate.
        // If it no longer names this project, try the project's own admission.
        // Both must match the immutable turn evidence on the owning disk.
        let checkout = match candidate {
            Some(selected)
                if Some(selected.source.execution_root.as_os_str())
                    == working.working_folder.as_deref().map(Path::as_os_str) =>
            {
                Some(selected)
            }
            _ => match (
                &working.repository,
                CheckoutSource::project(recorder.packing.git(), &recorder.pool, &working).await?,
            ) {
                (Some(repo), Some(source)) => Some(RunCheckout {
                    source,
                    place: working.place.clone(),
                    repo_mount_id: repo.repo_mount_id,
                    lineage_id: repo.lineage_id,
                }),
                _ => None,
            },
        };
        let mut plan = FilePlan {
            bring_back: false,
            place: working.place,
            session_id,
            checkout: working.working_folder,
            checkout_root: working
                .repository
                .as_ref()
                .map(|repo| repo.checkout().to_owned()),
            mount: working.repository.map(|repo| repo.repo_mount_id),
            sources: Vec::new(),
            origins: HashMap::new(),
            versions: Vec::new(),
            incomplete_anchor: false,
            omitted_mode: None,
            anchor_paths: HashSet::new(),
            after_images: HashMap::new(),
            links: HashMap::new(),
            shadows: HashMap::new(),
            volumes: Vec::new(),
            is_git: checkout
                .as_ref()
                .is_some_and(|checkout| !checkout.source.is_plain()),
            head_moves: Vec::new(),
            unmerged: HashSet::new(),
            branch_moved: HashSet::new(),
            also_changed_by: Vec::new(),
            commands_ran_after_point: false,
            ignored_folders: Vec::new(),
            uncovered: Vec::new(),
        };
        let Some(checkout) = checkout else {
            if working.shape == sidekicks_contracts::session::methods::SessionShape::Chat {
                return Ok(plan);
            }
            return Err(PutBackError::NoCheckout);
        };
        if plan.place != checkout.place
            || plan.checkout.as_deref().map(Path::as_os_str)
                != Some(checkout.source.execution_root.as_os_str())
        {
            return Err(PutBackError::NoCheckout);
        }
        let input = TurnSnapshotCaptureInput {
            checkout: recorder.capture_input(session_id, &checkout),
            point: RunSnapshotPoint::Turn {
                run_id,
                epoch: point.turn.epoch.0.get(),
                ordinal: point.turn.position.0.get(),
            },
        };
        let place = checkout.place.as_ref();
        let fork = matches!(comparison, TurnComparison::Fork(_));
        let compared = snapshots
            .read_turn_changes(place, &input, comparison)
            .await?;
        if compared.root.as_os_str() != checkout.source.checkout_root.as_os_str() {
            return Err(PutBackError::NoCheckout);
        }
        for path in &compared.committed {
            plan.branch_moved.insert(
                checkout_path(place, &compared.root, path).ok_or(PutBackError::NoCheckout)?,
            );
        }
        let report = recorder
            .inspect(
                place,
                Inspection {
                    source: checkout.source.clone(),
                    session: session_id,
                    volumes: Vec::new(),
                    before: compared.before.clone(),
                    evidence: compared.evidence,
                    linked: Vec::new(),
                    first: HashMap::new(),
                    absent_before: Vec::new(),
                    turn_exclusions: compared.excluded,
                    digests: if fork {
                        HashMap::new()
                    } else {
                        recorder
                            .after_digests(place, &compared.objects, &compared.changes)
                            .await?
                    },
                    changes: compared.changes,
                    large: Vec::new(),
                    unread: Vec::new(),
                },
            )
            .await?;
        let reading = report.reading;
        plan.after_images = report.after_images;
        plan.omitted_mode = compared.omitted_mode;
        plan.incomplete_anchor =
            compared.incomplete_anchor || (fork && reading.has_unverified_paths);
        if !fork && reading.has_unverified_paths {
            return Err(PutBackError::Checkout(std::io::Error::other(
                "Some file changes in this turn could not be verified.",
            )));
        }
        if compared.branch_moved {
            plan.branch_moved
                .extend(reading.versions.iter().map(|version| version.path.clone()));
        }
        let kept = recorder
            .keep_before_images(
                point.checkpoint_id.as_str(),
                copies.map_or(ImageUse::Preview, |hold| {
                    ImageUse::Temporary(session_id, hold)
                }),
                place,
                &compared.objects,
                &compared.before,
                &reading,
            )
            .await;
        let counts = HashMap::new();
        plan.sources.push(checkout);
        for (index, planned) in reading.versions.into_iter().enumerate() {
            let content = kept_content(&planned, &compared.before, &kept, &counts);
            if fork {
                plan.anchor_paths.insert(planned.path.clone());
            } else if matches!(
                content,
                CheckpointVersionContent::NotKept {
                    reason: NotKeptReason::Failed
                }
            ) {
                return Err(PutBackError::Checkout(std::io::Error::other(format!(
                    "Could not read the saved copy of {}",
                    planned.path.as_str()
                ))));
            }
            plan.origins.insert(planned.path.clone(), vec![0]);
            plan.versions.push(StoredCheckpointVersion {
                checkpoint_id: point.checkpoint_id.clone(),
                sequence: SafeInt::from_usize(index),
                history: None,
                version: CheckpointVersion {
                    path: planned.path,
                    leg: CheckpointVersionLeg::Command,
                    content,
                    parent_real_path: planned.parent_real_path,
                    window_id: None,
                    tool_call_id: None,
                },
            });
        }
        Ok(plan)
    }
}

impl FilePlan {
    /// Freeze the last writer after the live capture, under the restore hold when applying.
    pub(in crate::checkpoints) async fn check_recovery_writers(
        &mut self,
        reads: &DatabaseReadPool,
        point: &Checkpoint,
    ) -> Result<(), PutBackError> {
        let mut history = self.recovery_history(reads, point).await?;
        for stored in &mut self.versions {
            stored.history = history.remove(&stored.version.path);
        }
        Ok(())
    }

    /// A retry cannot adopt a new writer, even when the initial comparison found none.
    pub(in crate::checkpoints) async fn recheck_recovery_writers(
        &mut self,
        reads: &DatabaseReadPool,
        point: &Checkpoint,
    ) -> Result<(), PutBackError> {
        let history = self.recovery_history(reads, point).await?;
        for stored in &self.versions {
            let path = &stored.version.path;
            if stored.history.as_ref() != history.get(path) {
                self.after_images
                    .insert(path.clone(), AfterImage::Unverified);
            }
        }
        Ok(())
    }

    async fn recovery_history(
        &mut self,
        reads: &DatabaseReadPool,
        point: &Checkpoint,
    ) -> Result<HashMap<FilesystemPath, Box<WriteHistory>>, PutBackError> {
        if self.versions.is_empty() {
            return Ok(HashMap::new());
        }
        let paths = self
            .versions
            .iter()
            .map(|stored| stored.version.path.clone())
            .collect::<Vec<_>>();
        let point = point.clone();
        let writers = reads
            .read(ReadLength::Short, move |reader| {
                recovery_writers(reader, &point, &paths)
            })
            .await?;
        self.also_changed_by = writers
            .others
            .into_iter()
            .map(|(session_id, paths)| SessionRestoreAlsoChanged { session_id, paths })
            .collect();
        for path in writers.pending {
            self.after_images.insert(path, AfterImage::Unverified);
        }
        Ok(writers.history)
    }
}

// Keep the last active write per session in storage order. A later shared
// write can mask this session's own result until that other row is retired.
fn recovery_writers(
    reader: &Connection,
    point: &Checkpoint,
    paths: &[FilesystemPath],
) -> Result<RecoveryWriters, PutBackError> {
    static WRITERS: LazyLock<String> = LazyLock::new(|| {
        let pending = PENDING_PATHS.as_str();
        let active = ACTIVE_WRITE.as_str();
        format!(
            "WITH requested AS (SELECT value AS path FROM json_each(@paths)),
          writers(session_id, path, written) AS (
          SELECT other.session_id, changes.path, max(changes.rowid) AS written
          FROM session_checkpoints AS other
          JOIN checkpoint_versions AS changes ON changes.checkpoint_id = other.checkpoint_id
          JOIN sessions AS other_session ON other_session.id = other.session_id
          WHERE changes.path IN (SELECT path FROM requested)
            AND {active}
            AND other_session.place IS (SELECT place FROM sessions WHERE id = @sessionId)
            AND changes.recorded_at >= COALESCE(
              (SELECT occurred_at FROM session_events
                WHERE session_id = @sessionId AND sequence = @end),
              (SELECT created_at FROM sessions WHERE id = @sessionId))
          GROUP BY other.session_id, changes.path
          UNION ALL
          SELECT NULL, path, NULL FROM ({pending}) WHERE path IN (SELECT path FROM requested))
          SELECT owner.session_id, owner.path, latest.checkpoint_id, latest.sequence,
                 latest.recorded_at, latest.window_id, latest.tool_call_id, latest.executing_run_id,
                 latest.after_image
            FROM writers AS owner
            LEFT JOIN checkpoint_versions AS latest ON latest.rowid = owner.written
           ORDER BY owner.path, owner.written"
        )
    });
    let mut writers = RecoveryWriters::default();
    let mut statement = reader.prepare_cached(&WRITERS)?;
    let mut rows = statement.query(named_params! {
        "@sessionId": point.session_id.text().as_str(),
        "@paths": serde_json::to_string(paths)?,
        "@end": point.stop_sequence()
    })?;
    while let Some(row) = rows.next()? {
        let path = text_column(row, 1, FilesystemPath::new)?;
        let Some(owner) = optional_text_column(row, 0, |value| SessionId::new(&value))? else {
            writers.pending.push(path);
            continue;
        };
        let mut write =
            CheckpointWrite::read(row, 2, owner)?.ok_or(rusqlite::Error::InvalidQuery)?;
        if let Some(recorded) =
            optional_text_column(row, 8, |text| serde_json::from_str::<RecordedImage>(&text))?
        {
            write.stored_result = Some(recorded.image.comparison(
                &point.checkpoint_id,
                &path,
                &[&recorded.checkout],
            ));
        }
        if owner != point.session_id {
            writers.others.entry(owner).or_default().push(path.clone());
        }
        match writers.history.entry(path) {
            Entry::Occupied(mut entry) => entry.get_mut().record(write, point),
            Entry::Vacant(entry) => {
                entry.insert(Box::new(WriteHistory::new(write)));
            }
        }
    }
    Ok(writers)
}
