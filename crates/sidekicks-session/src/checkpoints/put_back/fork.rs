//! A fork starts at the parent's current commit. Read the selected
//! turn even when there is no subsequent prompt or recorded edit.

use std::sync::Arc;

use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::session::restore::{
    SessionRestorePreviewResponse, SessionRestoreUncoveredWork,
};
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{
    COPIES_LOCK, Checkpoint, CheckpointFiles, CopyHold, FileAction, FilePlan, FileRead,
    HeldFilePlan, PutBackError, TurnComparison, read_file_plan,
};

impl CheckpointFiles {
    /// The preview and the actual fork select the same evidence. The preview
    /// cannot promise that setup in a future checkout will leave a path alone.
    pub(crate) async fn preview_fork(
        &self,
        opening: &Checkpoint,
        next: Option<&Checkpoint>,
        head: &GitObjectId,
        prompt: &str,
    ) -> SessionRestorePreviewResponse {
        self.turn_capture
            .wait_for_capture(opening.run_id, opening.turn_number)
            .await;
        let mut response = SessionRestorePreviewResponse::default();
        let mut incomplete = true;
        if let Ok(plan) = self.fork_plan(opening, next, head, None).await {
            incomplete = plan.incomplete_anchor
                || plan
                    .versions
                    .iter()
                    .any(|stored| matches!(plan.action(&stored.version), FileAction::Failed));
            self.describe(opening, plan, &mut response);
        }
        if incomplete {
            response
                .uncovered_work
                .push(SessionRestoreUncoveredWork::Turn {
                    run_id: opening.run_id,
                    turn_number: opening.turn_number,
                    opening_words: crate::auto_title::first_words_of(prompt),
                    left_in: None,
                    unchecked: true,
                });
        }
        response
    }

    /// Retain the copies through worktree creation and provider handoff.
    pub(crate) async fn hold_fork_plan(
        &self,
        opening: &Checkpoint,
        next: Option<&Checkpoint>,
        head: &GitObjectId,
    ) -> HeldFilePlan {
        self.turn_capture
            .wait_for_capture(opening.run_id, opening.turn_number)
            .await;
        let copies = Arc::new(COPIES_LOCK.read(opening.session_id).await);
        HeldFilePlan {
            point: opening.clone(),
            plan: self
                .fork_plan(opening, next, head, Some(Arc::clone(&copies)))
                .await,
            _copies: copies,
        }
    }

    async fn fork_plan(
        &self,
        opening: &Checkpoint,
        next: Option<&Checkpoint>,
        head: &GitObjectId,
        copies: Option<CopyHold>,
    ) -> Result<FilePlan, PutBackError> {
        let capture = self
            .windows
            .read_turn_plan(
                opening,
                self.turn_capture.snapshots(),
                TurnComparison::Fork(head.clone()),
                copies.clone(),
            )
            .await
            .map_err(|error| {
                // Without the comparison we cannot rule out later commits,
                // even on files with a recorded original from a steer.
                tracing::warn!(%error, "the selected turn could not be read for the fork");
                PutBackError::MissingAnchor
            })?;
        let Some(next) = next.filter(|next| {
            next.run_id == opening.run_id
                && next.turn_number == opening.turn_number
                && next.turn.epoch == opening.turn.epoch
        }) else {
            return Ok(capture);
        };
        // Only the remaining steers in this turn can bridge the gap to
        // its end capture. Later turns can contain unrelated user edits.
        let next = next.clone();
        let mut earlier = self
            .reads
            .read(ReadLength::Long, move |reader| {
                read_file_plan(reader, &next, Some(FileRead::Steers))
            })
            .await?;
        earlier.include_turn(capture)?;
        self.check_links(earlier, copies).await
    }
}

impl FilePlan {
    fn include_turn(&mut self, turn: Self) -> Result<(), PutBackError> {
        if self.place != turn.place
            || self.mount != turn.mount
            || self.checkout_root.as_deref().map(|path| path.as_os_str())
                != turn.checkout_root.as_deref().map(|path| path.as_os_str())
            || self.checkout.as_deref().map(|path| path.as_os_str())
                != turn.checkout.as_deref().map(|path| path.as_os_str())
        {
            return Err(PutBackError::NoCheckout);
        }
        // An uncovered command prevents using the end images to fill
        // gaps. The comparison still protects later commits on steer paths.
        self.branch_moved.extend(turn.branch_moved);
        if self.incomplete_anchor {
            return Ok(());
        }
        self.omitted_mode = turn.omitted_mode;
        let recorded: std::collections::HashSet<_> = self
            .versions
            .iter()
            .map(|stored| stored.version.path.clone())
            .collect();
        let offset = self.sources.len();
        self.incomplete_anchor = turn.incomplete_anchor;
        self.sources.extend(turn.sources);
        for stored in turn.versions {
            let path = &stored.version.path;
            if !recorded.contains(path) {
                let origins = turn.origins.get(path).ok_or(PutBackError::NoCheckout)?;
                self.origins.insert(
                    path.clone(),
                    origins.iter().map(|index| offset + index).collect(),
                );
                self.anchor_paths.insert(path.clone());
                self.versions.push(stored);
            }
        }
        self.versions
            .sort_unstable_by(|a, b| a.version.path.cmp(&b.version.path));
        Ok(())
    }
}
