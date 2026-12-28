//! A walk can advance only its own filesystem's watermark, after all of its disk writes.

use std::error::Error;
use std::sync::Arc;
use std::time::SystemTime;

use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::WslPlace;
use sidekicks_std::retry::read::read_with_one_retry;
use sidekicks_workspace::managed::write_watcher::{
    ManagedWorkspaceReport, ManagedWorkspaceWrite, ManagedWorkspaceWriteKind,
};
use sidekicks_workspace::wsl::distribution_place;
use tokio::sync::mpsc;

use super::{ChatFileVersionError, ChatFileVersions, PathWrite, WorkspacePath};
use crate::refusals::ArtifactError;

/// A failed disk report forces the next walk to start from the last successful watermark.
#[derive(Default)]
pub(super) struct CaptureProgress {
    due: usize,
    pending: Option<SystemTime>,
    needs_walk: bool,
}

impl ChatFileVersions {
    /// Records the watch's reports in order. A failed write is logged and leaves the last
    /// good watermark in force while the reader continues with the remaining files.
    pub async fn record_reported_writes(
        &self,
        mut reports: mpsc::Receiver<ManagedWorkspaceReport>,
    ) {
        while let Some(report) = reports.recv().await {
            match report {
                ManagedWorkspaceReport::Write(write) => {
                    let place = write.distribution.clone();
                    if let Err(error) = self.take_reported_write(write).await {
                        let mut guard = self.lock_held_writes();
                        guard.progress.entry(place).or_default().needs_walk = true;
                        tracing::error!(
                            error = &error as &(dyn Error + 'static),
                            "a chat's file could not be recorded and will be walked again"
                        );
                    }
                }
                ManagedWorkspaceReport::Replaying(distribution) => {
                    // The new guest stream starts at its last stored watermark. Only a
                    // CaughtUp from that stream can acknowledge the replayed files.
                    let mut guard = self.lock_held_writes();
                    let progress = guard.progress.entry(Some(distribution)).or_default();
                    progress.pending = None;
                    progress.needs_walk = false;
                }
                ManagedWorkspaceReport::CaughtUp(distribution, instant) => {
                    self.keep_caught_up(distribution, instant).await;
                }
            }
        }
    }

    /// Keep the newest complete instant once every earlier disk report has settled.
    /// A call left open or a failed report preserves the previous restart point.
    pub async fn keep_caught_up(&self, distribution: Option<WslPlace>, instant: SystemTime) {
        {
            let mut guard = self.lock_held_writes();
            let progress = guard.progress.entry(distribution.clone()).or_default();
            if progress.needs_walk {
                return;
            }
            if progress.due > 0 {
                progress.pending = Some(instant);
                return;
            }
        }
        self.signals.watermark.store(distribution, instant).await;
    }

    /// Records the disk version or holds its report behind the tool calls on this path.
    /// Fails if the holder cannot be found or the version cannot be stored.
    pub(crate) async fn take_reported_write(
        &self,
        write: ManagedWorkspaceWrite,
    ) -> Result<(), ChatFileVersionError> {
        let key = read_with_one_retry(
            || self.reported_path(&write),
            |failure| !matches!(failure, ArtifactError::Refused(_)),
        )
        .await?;
        let Some(key) = key else {
            return Ok(());
        };
        let _path_hold = self.path_lock.acquire(key.clone()).await;
        if self.hold_report(&key, write.kind) {
            return Ok(());
        }
        self.record_disk(&key, write.kind).await
    }

    /// Defer a report behind the open calls on this path, counting it just once toward
    /// the next watermark even if the watch reports the path again.
    pub(super) fn hold_report(&self, key: &WorkspacePath, kind: ManagedWorkspaceWriteKind) -> bool {
        let mut guard = self.lock_held_writes();
        let Some(held) = guard.paths.get_mut(key) else {
            return false;
        };
        if held.report.replace(kind).is_none() {
            let place = distribution_place(key.0.place.as_ref()).cloned();
            guard.progress.entry(place).or_default().due += 1;
        }
        true
    }

    /// Finish the disk read even after a failed claim. A failed disk read or write holds
    /// back the watermark and propagates to the caller.
    pub(super) async fn finish_due_report(
        &self,
        key: &WorkspacePath,
        due: Option<ManagedWorkspaceWriteKind>,
    ) -> Result<(), ChatFileVersionError> {
        let result = match due {
            Some(kind) => self.record_disk(key, kind).await,
            None => Ok(()),
        };
        let place = distribution_place(key.0.place.as_ref()).cloned();
        let pending = {
            let mut guard = self.lock_held_writes();
            let progress = guard
                .progress
                .get_mut(&place)
                .expect("the disk report is due");
            progress.due -= 1;
            progress.needs_walk |= result.is_err();
            if progress.due == 0 && !progress.needs_walk {
                progress.pending.take()
            } else {
                None
            }
        };
        if let Some(instant) = pending {
            self.signals.watermark.store(place, instant).await;
        }
        result
    }

    // A write can race its own watch read or a guest reconnection. Retry once on the
    // same path under its existing hold. An admitted version is idempotent on reread.
    async fn record_disk(
        &self,
        key: &WorkspacePath,
        kind: ManagedWorkspaceWriteKind,
    ) -> Result<(), ChatFileVersionError> {
        read_with_one_retry(
            || async {
                let appender = Arc::clone(&self.appender);
                let Some((holder, _admission)) = self
                    .folder_usage
                    .admit_version(key.0.repo_mount_id, move |session| {
                        appender
                            .check_append(session, SessionEventType::ArtifactPublished)
                            .is_ok()
                    })
                    .await?
                else {
                    // A retained folder can still be read after its last chat
                    // moved away. No local session owns a new disk write.
                    return Ok(());
                };
                self.record_version(key, holder, PathWrite::OnDisk(kind))
                    .await?;
                Ok(())
            },
            |failure| match failure {
                // Purge, handover or recovery can close admission after selection.
                ChatFileVersionError::Artifact(ArtifactError::Refused(refusal)) => matches!(
                    refusal.code,
                    RefusalCode::SessionNotFound
                        | RefusalCode::SessionChangeRefused
                        | RefusalCode::SessionRebuilding
                        | RefusalCode::SessionHistoryDamaged
                ),
                ChatFileVersionError::Artifact(ArtifactError::WithCleanup(_)) => false,
                ChatFileVersionError::Artifact(_)
                | ChatFileVersionError::CallAlreadyOpen { .. }
                | ChatFileVersionError::FolderUsage(_)
                | ChatFileVersionError::Several(_) => true,
            },
        )
        .await
    }
}
