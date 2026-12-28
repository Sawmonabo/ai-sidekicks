//! A command window's close: the after-capture, the reading of what changed, each before-image
//! kept as a copy, the session's shadows brought up to date, and the one write that records the
//! versions and closes the window, then the pack and the reclaim of shadows nothing uses.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::io;
use std::sync::Arc;

use jiff::Timestamp;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::port::command_capture::CommandWindowEnd;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_workspace::git::turn_snapshot::command_capture::CommandCaptureAfter;
use sidekicks_workspace::git::turn_snapshot::command_capture::before_images::BeforeImage;
use sidekicks_workspace::git::turn_snapshot::command_capture::evidence::{
    FileEvidence, crlf_bytes,
};
use sidekicks_workspace::git::turn_snapshot::folder_work::{CaptureDrain, CaptureHold};
use sidekicks_workspace::git::turn_snapshot::repack::CapturedCommit;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;

use super::inspection::{Inspection, Report};
use super::large::{ShadowUpdate, Take, UpdatedShadows};
use super::versions::{PlannedContent, PlannedVersion, WindowReading};
use super::{
    BeforeCapture, OpenWindow, Registration, WindowFailure, WindowRecorder,
    uncovered_close_statements,
};
use crate::checkpoints::after_images::record;
use crate::checkpoints::copies::{
    CopyStore, FileCopyError, PendingCopy, copy_hashing, mark_unnamed_keep_session,
};
use crate::checkpoints::schema::{CheckpointVersionContent, CheckpointVersionLeg, NotKeptReason};
use crate::checkpoints::store::files::CopyHold;
use crate::checkpoints::store::shadows::{
    delete_unused_shadow_statement, retire_current_shadow_statement,
    unlink_window_shadows_statement, unused_shadows, volume_folders, window_shadows,
};
use crate::checkpoints::store::{
    CheckpointVersion, CommandComparison, CommandWindowClosing, CommandWindowId,
    close_command_window_statement, insert_version_statement,
};

impl super::CommandWindows {
    /// Deletes `session_id`'s shadows that are retired and used by no window or version, under its
    /// shadow lock, and removes each one's clone once the delete committed, answering whether it
    /// ran through. A failure after deletion leaves the session due an orphan walk.
    pub async fn reclaim_unused_shadows(&self, session_id: SessionId) -> bool {
        let recorder = Arc::clone(&self.recorder);
        let Ok(hold) = recorder.admit(session_id).await else {
            return false;
        };
        self.recorder
            .packing
            .folder_work()
            .finish_capture(hold, async move {
                recorder.reclaim_unused_shadows(session_id).await
            })
            .await
            .unwrap_or(false)
    }

    /// Waits for captures and queued writes before purge reads the volume folders.
    /// A stopped recorder can have cut a worker before its blocking call returned.
    pub async fn drain_for_purge(&self, session_id: SessionId) -> io::Result<CaptureDrain> {
        let recorder = &self.recorder;
        let drain = CaptureHold::drain_session(recorder.data_folder.path(), session_id).await?;
        recorder.writer.flush().await;
        if recorder.cut.is_cancelled() || recorder.packing.folder_work().is_cut() {
            return Err(io::Error::other("the command recorder is stopping"));
        }
        lock(&recorder.shadow_places).remove(&session_id);
        lock(&recorder.failed_sessions).remove(&session_id);
        lock(&recorder.open_windows).retain(|_, window| {
            window.as_ref().is_none_or(|open| match open {
                Registration::Capture(window) => window.session_id != session_id,
                Registration::Trigger {
                    session_id: owner, ..
                } => *owner != session_id,
            })
        });
        recorder.operations.forget(session_id);
        recorder.closed.notify_waiters();
        Ok(drain)
    }
}

/// Preview computes exactly the same hashes without publishing any bytes.
pub(super) enum ImageUse {
    Preview,
    Temporary(SessionId, CopyHold),
    Record(SessionId),
}

/// What a before-image's copy kept.
pub(super) enum KeptImage {
    /// The copy, by its content's hash.
    Copied {
        hash: Sha256Hex,
        lines: u64,
        size: u64,
        crlf: Option<(Sha256Hex, u64)>,
    },
    /// No copy, for this reason.
    NotKept(NotKeptReason),
}

/// Resolves one changed path against the images that were actually readable.
pub(super) fn kept_content(
    planned: &PlannedVersion,
    before: &FileEvidence,
    kept: &HashMap<GitObjectId, KeptImage>,
    counts: &HashMap<crate::checkpoints::store::shadows::ShadowId, u64>,
) -> CheckpointVersionContent {
    match &planned.content {
        PlannedContent::BeforeImage { blob } => match kept.get(blob) {
            Some(KeptImage::Copied {
                hash,
                lines,
                size,
                crlf,
            }) => {
                // Two files sharing one blob can have different raw line endings.
                let Some((hash, mode)) = std::iter::once((hash, *size))
                    .chain(crlf.as_ref().map(|(hash, size)| (hash, *size)))
                    .find_map(|(hash, size)| {
                        before
                            .permissions(planned.path.as_str(), size, hash.as_str())
                            .map(|mode| (hash, mode))
                    })
                else {
                    return CheckpointVersionContent::NotKept {
                        reason: NotKeptReason::Failed,
                    };
                };
                CheckpointVersionContent::Copy {
                    line_count: *lines,
                    hash: hash.clone(),
                    mode,
                }
            }
            Some(KeptImage::NotKept(reason)) => {
                CheckpointVersionContent::NotKept { reason: *reason }
            }
            None => CheckpointVersionContent::NotKept {
                reason: NotKeptReason::Failed,
            },
        },
        PlannedContent::Created => CheckpointVersionContent::Created,
        PlannedContent::NotKept(reason) => CheckpointVersionContent::NotKept { reason: *reason },
        PlannedContent::Shadow(shadow_id) => CheckpointVersionContent::Shadow {
            shadow_id: *shadow_id,
            line_count: counts.get(shadow_id).copied(),
        },
    }
}

impl WindowRecorder {
    // Marks `session_id`'s capture failed until its next capture succeeds.
    pub(super) fn mark_failed(&self, session_id: SessionId) {
        lock(&self.failed_sessions).insert(session_id);
    }

    // Closes `window_id` as `end` says: unrun with no after-capture, covered; with no before- or
    // after-capture, uncovered; otherwise with its versions. If even the uncovered write
    // fails, a waiter sees the unowned row and startup retries it.
    pub(super) async fn close(self: Arc<Self>, window_id: CommandWindowId, end: CommandWindowEnd) {
        // Reserve while taking the registration. Otherwise a completed
        // purge could forget its observation just before a failed read.
        let (mut window, hold) = {
            let mut windows = lock(&self.open_windows);
            let Some(window) = windows.get_mut(&window_id).and_then(Option::take) else {
                tracing::warn!(
                    window_id = window_id.text().as_str(),
                    "a command window closed that this daemon run never opened"
                );
                return;
            };
            let window = match window {
                Registration::Capture(window) => *window,
                Registration::Trigger { writes, .. } => {
                    windows.remove(&window_id);
                    if end == CommandWindowEnd::Unrun {
                        writes.unrun();
                    }
                    return;
                }
            };
            let hold = CaptureHold::session_owner(self.data_folder.path(), window.session_id);
            (window, hold)
        };
        let closing = super::WindowTransition {
            recorder: &self,
            window_id,
        };
        // A backstop can salvage undo images without knowing that the process has exited.
        if end == CommandWindowEnd::Untold
            && let Some(before) = &mut window.before
        {
            before.comparison = None;
        }
        let session_id = window.session_id;
        let Ok(hold) = hold else { return };
        match hold.session_present(&self.pool, session_id).await {
            Ok(false) => return,
            Ok(true) => {}
            Err(error) => {
                tracing::warn!(%session_id, error = &error as &(dyn Error + 'static),
                    "the session could not be checked, closing its command without a capture");
                window.before = None;
            }
        }
        let notices = match window.observed.take() {
            Some(observed) => self.operations.close(session_id, observed, end).await,
            None => Vec::new(),
        };
        self.finish_window(closing, end, window).await;
        self.operations.post(session_id, notices).await;
    }

    async fn finish_window(
        &self,
        closing: super::WindowTransition<'_>,
        end: CommandWindowEnd,
        window: OpenWindow,
    ) {
        let session_id = window.session_id;
        let window_id = closing.window_id;
        let before = match (end, &window.before) {
            // The command never ran, so there is nothing to lose.
            (CommandWindowEnd::Unrun, _) => {
                window.writes.unrun();
                return self.close_without_capture(closing, session_id, true).await;
            }
            // On a timeout the wrapper may have already started a write
            // while the before-image was being read.
            (_, _) if window.began != Some(true) => {
                return self.close_without_capture(closing, session_id, false).await;
            }
            (_, None) => {
                return self.close_without_capture(closing, session_id, false).await;
            }
            (CommandWindowEnd::Exited { .. } | CommandWindowEnd::Untold, Some(before)) => before,
        };
        let input = self.capture_input(session_id, &window.checkout);
        let place = window.checkout.place.as_ref();
        let results = match self
            .capture_large_results(window_id, &window, before, input.captured_at)
            .await
        {
            Ok(results) => results,
            Err(error) => {
                tracing::warn!(%session_id, error = &error as &(dyn Error + 'static),
                    "the command's large results could not be captured");
                return self.close_without_capture(closing, session_id, false).await;
            }
        };
        // The service logs a failed capture with its step.
        let Ok(mut after) = self
            .captures
            .capture_after(
                place,
                &input,
                &before.tree,
                &before.evidence,
                before.shadows.clone(),
            )
            .await
        else {
            return self.close_without_capture(closing, session_id, false).await;
        };
        if let Err(error) = window.writes.finish(&after.changes, None).await {
            tracing::warn!(
                %session_id,
                error = error.as_ref() as &(dyn Error + 'static),
                "could not record command changes for workflow review"
            );
        }
        let recorded = self
            .record_close(
                window_id,
                &window,
                before,
                results,
                &mut after,
                input.captured_at,
            )
            .await;
        match recorded {
            Ok(()) => {
                drop(closing);
                self.reclaim_unused_shadows(session_id).await;
            }
            Err(failure) => {
                tracing::warn!(
                    window_id = window_id.text().as_str(),
                    error = &failure as &(dyn Error + 'static),
                    "the command capture failed, closing uncovered"
                );
                self.close_without_capture(closing, session_id, false).await;
            }
        }
        // These objects are ready for packing even when the capture could not be written.
        let location = place.map(|place| (place, input.owner_folder.as_path()));
        self.packing.pack(location, &after.capture.objects).await;
    }

    // Closes `window_id` with no after-capture and unlinks its shadows, then reclaims the shadows
    // nothing uses any more.
    async fn close_without_capture(
        &self,
        closing: super::WindowTransition<'_>,
        session_id: SessionId,
        is_covered: bool,
    ) {
        let window_id = closing.window_id;
        let hold = self.shadow_lock.acquire(session_id).await;
        let statements = uncovered_close_statements(window_id, session_id, is_covered);
        let written = self.writer.write(statements).await;
        drop(hold);
        drop(closing);
        match written {
            Ok(_) => {
                self.reclaim_unused_shadows(session_id).await;
            }
            Err(failure) => log_unwritten_close(window_id, &WindowFailure::Write(failure)),
        }
    }

    // Reads what changed between `before` and `after`, keeps each before-image as a copy, takes
    // the fresh shadows under the session's shadow lock and writes the versions and the close in
    // one write there, the session's copies lock held shared from the first copy to that write.
    async fn record_close(
        &self,
        window_id: CommandWindowId,
        window: &OpenWindow,
        before: &BeforeCapture,
        mut results: UpdatedShadows,
        after: &mut CommandCaptureAfter,
        captured_at: Timestamp,
    ) -> Result<(), WindowFailure> {
        let session_id = window.session_id;
        let (mut linked, volumes) = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let linked = window_shadows(reader, window_id)?;
                let volumes = if linked.is_empty() {
                    Vec::new()
                } else {
                    volume_folders(reader, session_id)?
                };
                Ok::<_, WindowFailure>((linked, volumes))
            })
            .await?;
        let closing: HashSet<_> = results.links.iter().copied().collect();
        linked.retain(|shadow| !closing.contains(&shadow.shadow_id));
        let checkout = &window.checkout;
        if !checkout.source.accepts(&after.capture.source, false) {
            return Err(WindowFailure::Path(std::io::Error::other(
                "The command's checkout changed.",
            )));
        }
        let comparison = before.comparison.as_ref().filter(|digest| {
            after.changes.is_empty() && after.capture.comparison_digest().as_ref() == Some(*digest)
        });
        let digests = self
            .after_digests(
                checkout.place.as_ref(),
                &after.capture.objects,
                &after.changes,
            )
            .await
            .map_err(WindowFailure::Path)?;
        let Report {
            reading,
            counts,
            mut after_images,
        } = self
            .inspect(
                checkout.place.as_ref(),
                Inspection {
                    source: checkout.source.clone(),
                    session: session_id,
                    volumes,
                    before: before.evidence.clone(),
                    evidence: Some(std::mem::take(&mut after.capture.evidence)),
                    linked,
                    first: std::mem::take(&mut results.first),
                    absent_before: window.absent_before.clone(),
                    turn_exclusions: Vec::new(),
                    changes: std::mem::take(&mut after.changes),
                    large: std::mem::take(&mut after.capture.large_files),
                    unread: after
                        .capture
                        .unread_paths
                        .iter()
                        .map(|path| path.path.clone())
                        .collect(),
                    digests,
                },
            )
            .await
            .map_err(WindowFailure::Path)?;
        if !reading.unnamable.is_empty() {
            tracing::warn!(
                window_id = window_id.text().as_str(),
                count = reading.unnamable.len(),
                "a command window's changed paths no row can name were not recorded"
            );
        }
        // Held until the versions naming the copies are written, so the orphans walk keeps them.
        let copies_hold = PendingCopy::start(session_id).await;
        let kept = self
            .keep_before_images(
                window_id.text().as_str(),
                ImageUse::Record(session_id),
                window.checkout.place.as_ref(),
                &before.objects,
                &before.evidence,
                &reading,
            )
            .await;
        let mut incomplete = before.has_unverified_paths
            || reading.has_unverified_paths
            || !after.capture.skipped_embedded_repositories.is_empty();
        let mut failed_copy = false;
        let mut statements: Vec<WriteStatement> = reading
            .versions
            .iter()
            .map(|planned| {
                let content = kept_content(planned, &before.evidence, &kept, &counts);
                failed_copy |= matches!(
                    content,
                    CheckpointVersionContent::NotKept {
                        reason: NotKeptReason::Failed
                    }
                );
                insert_version_statement(
                    &window.checkpoint_id,
                    &CheckpointVersion {
                        path: planned.path.clone(),
                        leg: CheckpointVersionLeg::Command,
                        content,
                        parent_real_path: planned.parent_real_path.clone(),
                        window_id: Some(window_id),
                        tool_call_id: None,
                    },
                )
            })
            .collect();
        incomplete |= failed_copy;
        let unchanged = reading.versions.is_empty() && reading.unnamable.is_empty();
        statements.push(unlink_window_shadows_statement(window_id));
        let hold = self.shadow_lock.acquire(session_id).await;
        let written = match self
            .close_shadows(
                &hold,
                &checkout.source,
                window.checkout.place.as_ref(),
                reading,
                captured_at,
            )
            .await
        {
            Ok((shadows, fresh)) => {
                statements.extend(shadows);
                incomplete |= fresh.unnamable != 0;
                incomplete |= !results.keep_results(window_id, &mut after_images, &mut statements);
                statements.extend(after_images.iter().map(|(path, image)| {
                    record(
                        &window.checkpoint_id,
                        path,
                        Some(window_id),
                        checkout,
                        image,
                    )
                }));
                statements.push(close_command_window_statement(&CommandWindowClosing {
                    window_id,
                    tree_after: Some(after.capture.tree.clone()),
                    head_after: after.capture.head.clone(),
                    commit_after: Some(after.capture.objects.commit().clone()),
                    is_covered: !incomplete,
                    comparison: comparison
                        .filter(|_| !incomplete && unchanged)
                        .map(|digest| CommandComparison {
                            checkout: checkout.clone(),
                            digest: digest.clone(),
                        }),
                }));
                self.writer
                    .write(statements)
                    .await
                    .map(drop)
                    .map_err(WindowFailure::from)
            }
            Err(failure) => Err(failure),
        };
        drop(hold);
        // A normalized blob can be published and then rejected as a before-image
        // even when the rest of the window is written successfully.
        if written.is_ok() && !failed_copy {
            copies_hold.finish();
        }
        written
    }

    // The shadow rows a close writes under `hold`: each fresh shadow, the path's current one
    // retired first where one stands, and each shadow the reading retires that is still its path's
    // current one, since another window may have retired it or shadowed the path afresh since.
    async fn close_shadows(
        &self,
        hold: &KeyHold<'_, SessionId>,
        source: &CheckoutSource,
        place: Option<&Place>,
        reading: WindowReading,
        taken_at: Timestamp,
    ) -> Result<(Vec<WriteStatement>, super::UpdatedShadows), WindowFailure> {
        let session_id = *hold.key();
        if reading.fresh_shadows.is_empty() && reading.retired_shadows.is_empty() {
            return Ok((Vec::new(), super::UpdatedShadows::default()));
        }
        let current = self.current_shadows(session_id).await?;
        let mut statements = Vec::new();
        let retired: HashSet<_> = reading.retired_shadows.into_iter().collect();
        for shadow in current.values() {
            if retired.contains(&shadow.shadow_id) {
                statements.push(retire_current_shadow_statement(session_id, &shadow.path));
            }
        }
        let fresh = if reading.fresh_shadows.is_empty() {
            super::UpdatedShadows::default()
        } else {
            self.update_shadows(
                hold,
                place,
                ShadowUpdate {
                    source: source.clone(),
                    current,
                    listed: reading.fresh_shadows,
                    taken_at,
                    take: Take::Current,
                },
            )
            .await?
        };
        statements.extend(fresh.statements(session_id));
        Ok((statements, fresh))
    }

    /// Keeps a copy of each before-image in batches. A missing answer names a failed read.
    pub(super) async fn keep_before_images(
        &self,
        anchor: &str,
        usage: ImageUse,
        place: Option<&Place>,
        objects: &CapturedCommit,
        evidence: &FileEvidence,
        reading: &WindowReading,
    ) -> HashMap<GitObjectId, KeptImage> {
        let mut kept = HashMap::new();
        let mut sizes: HashMap<GitObjectId, HashSet<u64>> = HashMap::new();
        let blobs: Vec<GitObjectId> = reading
            .versions
            .iter()
            .filter_map(|planned| match &planned.content {
                PlannedContent::BeforeImage { blob } => {
                    if let Some(size) = evidence.filtered_size(planned.path.as_str()) {
                        sizes.entry(blob.clone()).or_default().insert(size);
                    }
                    Some(blob.clone())
                }
                PlannedContent::Created
                | PlannedContent::NotKept(_)
                | PlannedContent::Shadow(_) => None,
            })
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if blobs.is_empty() {
            return kept;
        }
        let (store, temporary) = match usage {
            ImageUse::Preview => (None, None),
            ImageUse::Record(session_id) | ImageUse::Temporary(session_id, _) => {
                let data = self.data_folder.clone();
                let temporary = match usage {
                    ImageUse::Temporary(_, hold) => Some((session_id, hold)),
                    ImageUse::Record(_) | ImageUse::Preview => None,
                };
                let opening = temporary.clone();
                let store = match self
                    .packing
                    .folder_work()
                    .run_blocking(move || {
                        let _copies = opening;
                        CopyStore::open(data, session_id)
                    })
                    .await
                {
                    Ok(Ok(store)) => store,
                    Ok(Err(error)) => {
                        log_unkept_images(anchor, &error);
                        return kept;
                    }
                    Err(error) => {
                        log_unkept_images(anchor, &error);
                        return kept;
                    }
                };
                (Some(store), temporary)
            }
        };
        let mut images = match self
            .captures
            .read_before_images(place, objects, blobs)
            .await
        {
            Ok(images) => images,
            Err(error) => {
                log_unkept_images(anchor, &error);
                return kept;
            }
        };
        let sizes = Arc::new(sizes);
        let mut failed_copies = 0_usize;
        let mut first_failure: Option<FileCopyError> = None;
        loop {
            let batch = match images.next_batch().await {
                Ok(Some(batch)) => batch,
                Ok(None) => break,
                Err(error) => {
                    log_unkept_images(anchor, &error);
                    break;
                }
            };
            let store = store.clone();
            let temporary = temporary.clone();
            let sizes = Arc::clone(&sizes);
            let copied = self
                .packing
                .folder_work()
                .run_blocking(move || {
                    let copied = batch
                        .into_iter()
                        .map(|(blob, image)| {
                            let kept = keep_image(store.as_ref(), image, sizes.get(&blob));
                            (blob, kept)
                        })
                        .collect::<Vec<_>>();
                    // A canceled request can drop its future before this
                    // blocking batch finishes publishing temporary images.
                    if let Some((session_id, _hold)) = temporary {
                        mark_unnamed_keep_session(session_id);
                    }
                    copied
                })
                .await;
            let copied = match copied {
                Ok(copied) => copied,
                Err(error) => {
                    log_unkept_images(anchor, &error);
                    break;
                }
            };
            for (blob, outcome) in copied {
                let image = outcome.unwrap_or_else(|failure| {
                    failed_copies += 1;
                    first_failure.get_or_insert(failure);
                    KeptImage::NotKept(NotKeptReason::Failed)
                });
                kept.insert(blob, image);
            }
        }
        if let Some(failure) = first_failure {
            tracing::warn!(
                anchor,
                count = failed_copies,
                error = &failure as &(dyn Error + 'static),
                "the before-images could not all be copied"
            );
        }
        kept
    }

    // Deletes `session_id`'s shadows that are retired and used by no window or version, under its
    // shadow lock, and removes each one's clone once the delete committed; answers whether the
    // reclaim ran through, a failure logged.
    pub(super) async fn reclaim_unused_shadows(&self, session_id: SessionId) -> bool {
        let copies = PendingCopy::start(session_id).await;
        let hold = self.shadow_lock.acquire(session_id).await;
        let reclaimed = async {
            let (unused, place) = self
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, WindowFailure>((
                        unused_shadows(reader, session_id)?,
                        crate::directory::lookups::read_session_place(reader, &session_id)?,
                    ))
                })
                .await?;
            if unused.is_empty() {
                return Ok(());
            }
            let deletes = unused
                .iter()
                .map(|shadow| delete_unused_shadow_statement(shadow.shadow_id))
                .collect();
            if let Some(distribution) = sidekicks_workspace::wsl::distribution_place(place.as_ref())
            {
                let git = self.packing.git();
                if !sidekicks_platforms::wsl::is_live(git.spawner(), distribution) {
                    return Ok(());
                }
                let folders = self.shadow_folders(&hold).await?;
                self.writer.write(deletes).await?;
                crate::checkpoints::distribution::reclaim(
                    git,
                    distribution,
                    session_id,
                    folders,
                    unused,
                )
                .await
                .map_err(WindowFailure::ShadowPlaces)?;
            } else {
                let places = self.shadow_places(&hold).await?;
                // The cached places may predate a change of data folder. Keep the rows
                // for a retry if their original store is already unavailable.
                let data = self.data_folder.clone();
                self.packing
                    .folder_work()
                    .run_blocking(move || data.verify())
                    .await?
                    .map_err(WindowFailure::ShadowPlaces)?;
                self.writer.write(deletes).await?;
                self.packing
                    .folder_work()
                    .run_blocking(move || super::large::reclaim(&lock(&places), &unused))
                    .await?
                    .map_err(WindowFailure::ShadowPlaces)?;
            }
            Ok::<_, WindowFailure>(())
        }
        .await;
        drop(hold);
        if let Err(error) = &reclaimed {
            tracing::warn!(
                session_id = %session_id,
                error = error as &(dyn Error + 'static),
                "a session's unused shadows could not be reclaimed"
            );
        } else {
            copies.finish();
        }
        reclaimed.is_ok()
    }
}

// What `image` keeps: its bytes as a copy, or why none is kept.
fn keep_image(
    store: Option<&CopyStore>,
    image: BeforeImage,
    sizes: Option<&HashSet<u64>>,
) -> Result<KeptImage, FileCopyError> {
    let measure = |mut bytes: &[u8]| match store {
        Some(store) => store.keep_copy_from(bytes),
        None => copy_hashing(&mut bytes, &mut std::io::sink()).map_err(FileCopyError::Io),
    };
    match image {
        BeforeImage::Read(bytes) => {
            let (hash, lines) = measure(&bytes)?;
            let crlf = if let Some(sizes) = sizes
                && sizes.iter().any(|&size| size > bytes.len() as u64)
                && let Some(candidate) = crlf_bytes(&bytes)
                && sizes.contains(&(candidate.len() as u64))
            {
                // An unavailable alternate must not discard a valid raw copy.
                match measure(&candidate) {
                    Ok((hash, _)) => Some((hash, candidate.len() as u64)),
                    Err(error) => {
                        tracing::warn!(
                            error = &error as &(dyn Error + 'static),
                            "the CRLF copy could not be kept"
                        );
                        None
                    }
                }
            } else {
                None
            };
            Ok(KeptImage::Copied {
                crlf,
                hash,
                lines,
                size: bytes.len() as u64,
            })
        }
        BeforeImage::Missing => Ok(KeptImage::NotKept(NotKeptReason::Failed)),
        BeforeImage::OverBound { .. } => Ok(KeptImage::NotKept(NotKeptReason::TooLarge)),
    }
}

fn log_unkept_images(anchor: &str, error: &(dyn Error + 'static)) {
    tracing::warn!(anchor, error, "the remaining before-images were not kept");
}

fn log_unwritten_close(window_id: CommandWindowId, failure: &WindowFailure) {
    tracing::warn!(
        window_id = window_id.text().as_str(),
        error = failure as &(dyn Error + 'static),
        "a command window's close was not written; the next start settles it uncovered"
    );
}
