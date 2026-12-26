//! The `creating` row a new tree holds from before git runs: written with `worktree.created` at the
//! first name the walk hands git, moved to each next name before git tries it, and stamped with
//! its verified registration once Git has made it. A stop at any point so leaves a row naming the
//! folder and branch git was given, which the start settles.

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::appender::SessionEventLinkage;

use super::{
    CreateWorktreeInput, WorktreeCreationError, branch_ref_name, event_input, mark_failed_statement,
};
use crate::git::worktree::event_emitter::WorktreeEventEmitter;
use crate::git::worktree::naming::WorktreeName;
use crate::git::worktree::rows::{
    NewWorktreeRow, insert_worktree_statement, is_unique_refusal, move_creating_row_statement,
};

/// The row of one creation, written at the first name git is handed.
pub(super) struct CreatingRow<'a> {
    writer: &'a DatabaseWriter,
    events: Option<&'a WorktreeEventEmitter>,
    input: &'a CreateWorktreeInput,
    base_ref: &'a GitRefName,
    is_written: bool,
}

/// Whether the row took a name: held, or refused by the active-branch index, a live tree holding
/// the name's branch.
pub(super) enum NameHold {
    /// The row names it.
    Held,
    /// A live tree holds its branch.
    BranchTaken,
}

impl<'a> CreatingRow<'a> {
    /// The row of `input`'s tree, cut from `base_ref`, not yet written.
    pub(super) fn new(
        writer: &'a DatabaseWriter,
        events: Option<&'a WorktreeEventEmitter>,
        input: &'a CreateWorktreeInput,
        base_ref: &'a GitRefName,
    ) -> Self {
        Self {
            writer,
            events,
            input,
            base_ref,
            is_written: false,
        }
    }

    /// Writes the row at `name` before git runs there: with `worktree.created` the first time,
    /// moved to `name` after. Answers [`NameHold::BranchTaken`] where the active-branch index
    /// refuses the name. Fails with `FolderText` for a folder no row can hold, else as the write
    /// fails.
    pub(super) async fn hold(
        &mut self,
        name: &WorktreeName,
    ) -> Result<NameHold, WorktreeCreationError> {
        let fs_root = FilesystemPath::new(name.folder_path.to_string_lossy().into_owned())
            .map_err(WorktreeCreationError::FolderText)?;
        let branch_name = branch_ref_name(name);
        let worktree_id = self.input.worktree_id;
        if self.is_written {
            let moved = self
                .writer
                .write(vec![move_creating_row_statement(
                    self.input.repo_mount_id,
                    &worktree_id,
                    &branch_name,
                    &fs_root,
                )])
                .await;
            return match moved {
                Ok(_) => Ok(NameHold::Held),
                Err(failure) if is_unique_refusal(&failure) => Ok(NameHold::BranchTaken),
                Err(failure) => Err(WorktreeCreationError::RowWrite(failure)),
            };
        }
        let now = WireInstant::now();
        let row = NewWorktreeRow {
            id: worktree_id,
            repo_mount_id: self.input.repo_mount_id,
            created_by_session_id: self.input.session_id,
            created_by_run_id: self.input.run_id,
            branch_name,
            base_ref: self.base_ref.clone(),
            fs_root,
            registration: None,
            now: now.clone(),
        };
        let Some(events) = self.events else {
            // A session that does not yet exist cannot take lifecycle events. Its birth later
            // records both events together, but the name reservation must precede git as usual.
            return match self
                .writer
                .write(vec![insert_worktree_statement(&row)])
                .await
            {
                Ok(_) => {
                    self.is_written = true;
                    Ok(NameHold::Held)
                }
                Err(failure) if is_unique_refusal(&failure) => Ok(NameHold::BranchTaken),
                Err(failure) => Err(WorktreeCreationError::RowWrite(failure)),
            };
        };
        let recorded = events
            .emit_worktree_created(
                event_input(self.input, worktree_id),
                None,
                SessionEventLinkage {
                    cancel_before_queue: self.input.cancel_before_queue.clone(),
                    occurred_at: Some(now),
                    correlation_id: self.input.correlation_id.clone(),
                    transactional_prelude: vec![insert_worktree_statement(&row)],
                    ..SessionEventLinkage::default()
                },
            )
            .await;
        match recorded {
            Ok(_) => {
                self.is_written = true;
                Ok(NameHold::Held)
            }
            Err(failure) if failure.write_error().is_some_and(is_unique_refusal) => {
                Ok(NameHold::BranchTaken)
            }
            Err(failure) => Err(WorktreeCreationError::Record(failure)),
        }
    }

    /// Marks a written row `failed` when the add cannot be verified. Any unverified
    /// files remain at the recorded path. Does nothing for a row never
    /// written. Fails as the write fails.
    pub(super) async fn mark_failed(&self) -> Result<(), WorktreeCreationError> {
        if !self.is_written {
            return Ok(());
        }
        self.writer
            .write(vec![mark_failed_statement(&self.input.worktree_id)])
            .await
            .map(drop)
            .map_err(WorktreeCreationError::RowWrite)
    }
}
