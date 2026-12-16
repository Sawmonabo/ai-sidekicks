//! The provider may write a turn the local log never saw. There is no later prompt whose
//! before-images can be used. Resolve changes against the last agreed turn end instead.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use jiff::Timestamp;
use rusqlite::Connection;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::SessionRestoreAlsoChanged;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::text_column;
use sidekicks_workspace::git::turn_snapshot::capture::CheckoutCaptureInput;
use sidekicks_workspace::git::turn_snapshot::refs::RunSnapshotPoint;
use sidekicks_workspace::git::turn_snapshot::retention::RunContextKey;
use sidekicks_workspace::git::turn_snapshot::service::{
    TurnSnapshotCaptureInput, TurnSnapshotService,
};
use sidekicks_workspace::working_folder::read_working_folder;

use super::CommandWindows;
use super::close::kept_content;
use super::versions::{WindowChanges, read_window_changes};
use crate::checkpoints::copies::mark_unnamed_keep_session;
use crate::checkpoints::put_back::PutBackError;
use crate::checkpoints::schema::{CheckpointVersionContent, CheckpointVersionLeg, NotKeptReason};
use crate::checkpoints::store::files::FilePlan;
use crate::checkpoints::store::{
    Checkpoint, CheckpointBoundary, CheckpointVersion, StoredCheckpointVersion,
};
use crate::run::checkout::read_run_checkout;

impl CommandWindows {
    /// Reads a provider-only turn's file changes. The caller holds the copies lock until all
    /// applicable images have been put back or the preview finished.
    pub(in crate::checkpoints) async fn read_turn_plan(
        &self,
        point: &Checkpoint,
        snapshots: &TurnSnapshotService,
    ) -> Result<FilePlan, PutBackError> {
        let session_id = point.session_id;
        let run_id = point.run_id;
        let recorder = &self.recorder;
        let (checkout, working) = recorder
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, PutBackError>((
                    read_run_checkout(reader, RunContextKey::from(run_id))?,
                    read_working_folder(reader, &session_id)?,
                ))
            })
            .await?;
        let mut plan = FilePlan {
            session_id,
            checkout: working.working_folder,
            checkout_root: working.repository.and_then(|mount| mount.checkout_root),
            versions: Vec::new(),
            shadows: HashMap::new(),
            volumes: Vec::new(),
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
        if plan.checkout.as_ref() != Some(&checkout.execution_root) {
            return Err(PutBackError::NoCheckout);
        }
        let input = TurnSnapshotCaptureInput {
            checkout: CheckoutCaptureInput {
                owner_folder: session_storage_folder(&recorder.data_folder, &session_id),
                is_plain: checkout.is_plain,
                execution_root: checkout.execution_root.clone(),
                checkout_root: checkout.checkout_root,
                lineage_id: checkout.lineage_id,
                captured_at: Timestamp::now(),
            },
            point: RunSnapshotPoint::Turn {
                run_id,
                epoch: point.turn.epoch.0.get(),
                ordinal: point.turn.position.0.get(),
            },
        };
        let place = checkout.place.as_ref();
        let compared = snapshots
            .read_turn_changes(place, &input, point.boundary == CheckpointBoundary::Start)
            .await?;
        let mut reading = read_window_changes(&WindowChanges {
            checkout_real_path: &compared.root,
            changes: &compared.changes,
            linked_shadows: &[],
            absent_before: &HashSet::new(),
            after_left_out: &[],
            recorded: &HashSet::new(),
        });
        if !reading.unnamable.is_empty() {
            return Err(PutBackError::Checkout(std::io::Error::other(
                "The turn contains a path this machine cannot name",
            )));
        }
        let working = recorder
            .packing
            .folder_work()
            .run_blocking(move || sidekicks_platforms::real_path(&checkout.execution_root))
            .await??;
        reading.versions.retain_mut(|version| {
            let path = Path::new(version.path.as_str());
            if !path.starts_with(&working) {
                return false;
            }
            if compared.branch_moved {
                plan.branch_moved.insert(version.path.clone());
            }
            if let Ok(relative) = path.strip_prefix(&compared.root)
                && relative
                    .ancestors()
                    .any(|part| compared.excluded.contains(part))
            {
                version.content = super::versions::PlannedContent::NotKept(NotKeptReason::TooLarge);
            }
            true
        });
        let kept = recorder
            .keep_before_images(
                point.checkpoint_id.as_str(),
                session_id,
                place,
                &compared.objects,
                &reading,
            )
            .await;
        // The images only live through this restore. The next orphan sweep reclaims them.
        mark_unnamed_keep_session(session_id);
        let counts = HashMap::new();
        let mut paths = Vec::new();
        for (index, planned) in reading.versions.into_iter().enumerate() {
            let content = kept_content(&planned.content, &kept, &counts);
            if matches!(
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
            paths.push(planned.path.clone());
            plan.versions.push(StoredCheckpointVersion {
                checkpoint_id: point.checkpoint_id.clone(),
                sequence: SafeInt::from_usize(index),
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
        if !paths.is_empty() {
            let end = point.stop_sequence();
            plan.also_changed_by = recorder
                .pool
                .read(ReadLength::Short, move |reader| {
                    changed_by_others(reader, session_id, end, &paths)
                })
                .await?;
        }
        Ok(plan)
    }
}

fn changed_by_others(
    reader: &Connection,
    session_id: SessionId,
    end: i64,
    paths: &[FilesystemPath],
) -> Result<Vec<SessionRestoreAlsoChanged>, PutBackError> {
    let mut changes: Vec<SessionRestoreAlsoChanged> = Vec::new();
    let mut statement = reader.prepare_cached(
        "SELECT DISTINCT other.session_id, version.path FROM session_checkpoints AS other
          JOIN checkpoint_versions AS version ON version.checkpoint_id = other.checkpoint_id
          WHERE other.session_id <> ?1 AND version.path IN (SELECT value FROM json_each(?2))
            AND version.recorded_at >= (SELECT occurred_at FROM session_events
              WHERE session_id = ?1 AND sequence = ?3)
          ORDER BY other.session_id, version.path",
    )?;
    for row in statement.query_map(
        rusqlite::params![
            session_id.text().as_str(),
            serde_json::to_string(paths)?,
            end
        ],
        |row| {
            Ok((
                text_column(row, 0, |value| SessionId::new(&value))?,
                text_column(row, 1, FilesystemPath::new)?,
            ))
        },
    )? {
        let (other, path) = row?;
        if let Some(last) = changes.last_mut()
            && last.session_id == other
        {
            last.paths.push(path);
        } else {
            changes.push(SessionRestoreAlsoChanged {
                session_id: other,
                paths: vec![path],
            });
        }
    }
    Ok(changes)
}
