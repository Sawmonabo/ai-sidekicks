//! The pending move a session's row holds: its read, and each change to it, written in one write
//! with the `session.pendingWorkingFolder.changed` that carries the move waiting after it, so every
//! window of the session follows the row. A write that changes nothing appends nothing, and nor
//! does one that changes only the workspace a move waiting at the same folder was asked for, which
//! no event carries. When a run boundary finds the tree gone, the clear names the dropped move.

use std::borrow::Cow;

use notify::Watcher;
use rusqlite::{OptionalExtension, named_params};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::repo::mount::WorkspaceId;
use sidekicks_contracts::session::directory::{
    SessionPendingWorkingFolderChangedPayload, SessionRemovedTreeMove,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionPendingWorkingFolder;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, StatementResult, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{optional_text_column, text_column};
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::log_service::{EventAppendError, SessionAppendRefusal};
use sidekicks_store::events::session::append_lock::{SESSION_APPEND_LOCK, SessionAppendHold};
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventDraft, SessionEventEmitError, SessionEventLinkage,
};
use sidekicks_workspace::execution_root::AdmittedMove;

use super::{SessionWorkingFolderError, SessionWorkingFolders};
use crate::directory::lookups::session_exists_statement;

const SELECT_PENDING_SQL: &str =
    "SELECT pending_working_folder, pending_working_folder_workspace_id, pending_worktree_id
  FROM sessions WHERE id = @session_id";

// Writes the move only where its folder differs from the one stored, so a request for a move to
// the folder already waiting, or a clear with none waiting, writes nothing here.
const STORE_PENDING_SQL: &str = "UPDATE sessions
  SET pending_working_folder = @path, pending_working_folder_workspace_id = @workspace_id,
      pending_worktree_id = @worktree_id
  WHERE id = @session_id AND pending_working_folder IS NOT @path";

// Writes the workspace of a move to the folder already waiting, only where it differs. Its own
// write: a refused statement keeps none of its write, and a write's event is appended whatever its
// statements changed, so it cannot sit in the store's write, whose event it must not append.
const STORE_PENDING_WORKSPACE_SQL: &str = "UPDATE sessions
  SET pending_working_folder_workspace_id = @workspace_id, pending_worktree_id = @worktree_id
  WHERE id = @session_id AND pending_working_folder IS @path
    AND (pending_working_folder_workspace_id IS NOT @workspace_id
         OR pending_worktree_id IS NOT @worktree_id)";

// Clears the pending move only while it still names `@path` and `@workspace_id`, so a newer
// request survives.
const CLEAR_PENDING_AT_SQL: &str = "UPDATE sessions
  SET pending_working_folder = NULL, pending_working_folder_workspace_id = NULL,
      pending_worktree_id = NULL
  WHERE id = @session_id AND pending_working_folder = @path
    AND pending_working_folder_workspace_id = @workspace_id AND pending_worktree_id IS @worktree_id";

// A worktree id names exactly one checkout, even when the requested path was an alias.
const SELECT_INTO_TREE_SQL: &str = "SELECT id, pending_working_folder
  FROM sessions WHERE pending_worktree_id = @tree ORDER BY id";

const REBASE_PENDING_SQL: &str = "UPDATE sessions SET pending_working_folder = @path
  WHERE id = @session_id AND pending_working_folder = @old_path AND pending_worktree_id = @tree";

// Where a store's write puts the session's check, refused for a session with no row.
const STORE_SESSION_CHECK_INDEX: usize = 0;

// Where a store's write puts the change, refused when the row already holds a move to that folder.
const STORE_CHANGE_INDEX: usize = 1;

/// Where a write that clears a move as read puts the clear, refused when another caller cleared or
/// replaced the move first.
pub(super) const CLEAR_INDEX: usize = 0;

/// A move held on the session's row: the folder, as stored, and the workspace it was asked for.
pub(super) struct PendingMove {
    /// The folder, as stored.
    pub(super) path: FilesystemPath,
    /// The tree the person selected, absent for a personal checkout.
    pub(super) tree: Option<WorktreeId>,
    /// The workspace it was asked for.
    pub(super) workspace_id: WorkspaceId,
}

/// Why a move as read is cleared, which the clear's event says.
#[derive(Clone, Copy)]
pub(super) enum PendingClearCause {
    /// The move was taken, or a removal through the app cleared it.
    Unnamed,
    /// The tree the move went to was removed or deleted outside the app since it was asked for.
    TreeRemoved,
}

/// The clear of a move as read and the event saying none waits, which go in one write.
pub(super) struct PendingClear {
    /// The clear, which holds only while the row still names the move.
    pub(super) statement: WriteStatement,
    /// The event saying no move waits, and naming the move where `cause` is its removed tree.
    pub(super) event: SessionEventDraft,
}

impl PendingClear {
    /// The clear of `pending`, the session's move as read, for `cause`. Fails when the event cannot
    /// be drafted.
    pub(super) fn of(
        session_id: SessionId,
        pending: &PendingMove,
        cause: PendingClearCause,
    ) -> Result<Self, SessionEventEmitError> {
        let removed_tree_move = match cause {
            PendingClearCause::Unnamed => None,
            PendingClearCause::TreeRemoved => Some(pending.path.clone()),
        };
        Ok(Self {
            statement: WriteStatement {
                sql: Cow::Borrowed(CLEAR_PENDING_AT_SQL),
                bindings: StatementBindings::Named(vec![
                    text_binding("@session_id", session_id.text().as_str()),
                    text_binding("@path", pending.path.as_str()),
                    nullable_text_binding(
                        "@worktree_id",
                        pending
                            .tree
                            .map(|tree| tree.text())
                            .as_ref()
                            .map(UuidText::as_str),
                    ),
                    text_binding("@workspace_id", pending.workspace_id.text().as_str()),
                ]),
                expected_row_count: Some(1),
            },
            event: draft_pending_changed(session_id, None, removed_tree_move)?,
        })
    }
}

impl<W: Watcher + Send + Sync + 'static> SessionWorkingFolders<W> {
    /// `None` for a session with no row, else its pending move.
    pub(super) async fn read_pending(
        &self,
        session_id: SessionId,
    ) -> Result<Option<Option<PendingMove>>, SessionWorkingFolderError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(SELECT_PENDING_SQL)?
                    .query_row(
                        named_params! { "@session_id": session_id.text().as_str() },
                        |row| {
                            let Some(path) = optional_text_column(row, 0, FilesystemPath::new)?
                            else {
                                return Ok(None);
                            };
                            Ok(Some(PendingMove {
                                path,
                                tree: optional_text_column(row, 2, |text| WorktreeId::new(&text))?,
                                workspace_id: text_column(row, 1, |text| WorkspaceId::new(&text))?,
                            }))
                        },
                    )
                    .optional()?)
            })
            .await
    }

    /// Stores `pending`, a folder and the workspace it was asked for, as the session's pending
    /// move, or clears it with `None`, with the event saying so; a move to the folder already
    /// waiting writes only its workspace, where that differs, with no event, under the session's
    /// append hold taken for both writes, so no change to the move lands between them. Refuses
    /// `session.notFound` for a session purged meanwhile, and fails as a write fails.
    pub(super) async fn store_pending(
        &self,
        session_id: SessionId,
        pending: Option<(&FilesystemPath, WorkspaceId, &AdmittedMove<'_>)>,
        cancel_before_queue: Option<AppendCancellation>,
    ) -> Result<(), SessionWorkingFolderError> {
        let workspace_text = pending.map(|(_, id, _)| id.text());
        let tree = pending
            .and_then(|(_, _, target)| target.worktree_id())
            .map(|id| id.text());
        let guard = pending.map(|(_, _, target)| target.pending_guard());
        let statement = |sql: &'static str, expected_row_count| WriteStatement {
            sql: Cow::Borrowed(sql),
            bindings: StatementBindings::Named(vec![
                text_binding("@session_id", session_id.text().as_str()),
                nullable_text_binding("@path", pending.map(|(path, _, _)| path.as_str())),
                nullable_text_binding("@worktree_id", tree.as_ref().map(UuidText::as_str)),
                nullable_text_binding(
                    "@workspace_id",
                    workspace_text.as_ref().map(UuidText::as_str),
                ),
            ]),
            expected_row_count,
        };
        let event =
            draft_pending_changed(session_id, pending.map(|(path, _, _)| path.clone()), None)?;
        let mut prelude = vec![
            session_exists_statement(&session_id),
            statement(STORE_PENDING_SQL, Some(1)),
        ];
        prelude.extend(guard.clone());
        // Every change to a pending move is an append on the session, so none lands between the
        // refused store and the workspace's write while this hold is taken.
        let append_hold = SESSION_APPEND_LOCK.acquire(session_id).await;
        match self
            .append_pending(
                event,
                prelude,
                Some(&append_hold),
                cancel_before_queue.clone(),
            )
            .await
        {
            Ok(()) => Ok(()),
            Err(error) => match error.refused_statement_index() {
                Some(STORE_SESSION_CHECK_INDEX) => Err(session_not_found(&session_id).into()),
                Some(STORE_CHANGE_INDEX) => {
                    let mut updates = vec![statement(STORE_PENDING_WORKSPACE_SQL, None)];
                    updates.extend(guard);
                    let ownership_index = updates.len();
                    updates.push(
                        sidekicks_store::events::session::ownership::writable_statement(session_id),
                    );
                    // The refused append committed nothing. This eventless update is its
                    // own admission while we still hold the session append lock.
                    if cancel_before_queue
                        .as_ref()
                        .is_some_and(AppendCancellation::is_canceled)
                    {
                        return Err(SessionEventEmitError::from(SessionEventAppendError::Append(
                            EventAppendError::Canceled,
                        ))
                        .into());
                    }
                    match self.writer.write(updates).await {
                        Ok(_) => Ok(()),
                        Err(error) if error.refused_statement_index() == Some(ownership_index) => {
                            Err(SessionWorkingFolderError::Refused(
                                SessionAppendRefusal::ReadOnly.into(),
                            ))
                        }
                        Err(error) => Err(error.into()),
                    }
                }
                Some(_) | None => Err(SessionEventEmitError::from(error).into()),
            },
        }
    }

    /// Clears `pending`, the session's pending move as read, for `cause`, with the event saying so;
    /// `false` when another caller cleared or replaced it first, so nothing was written.
    pub(super) async fn clear_pending(
        &self,
        session_id: SessionId,
        pending: &PendingMove,
        cause: PendingClearCause,
    ) -> Result<bool, SessionWorkingFolderError> {
        let clear = PendingClear::of(session_id, pending, cause)?;
        match self
            .append_pending(clear.event, vec![clear.statement], None, None)
            .await
        {
            Ok(()) => Ok(true),
            Err(error) if error.refused_statement_index() == Some(CLEAR_INDEX) => Ok(false),
            Err(error) => Err(SessionEventEmitError::from(error).into()),
        }
    }

    /// Commit every affected session's path and notice with the tree move.
    /// Compare the whole set as well as the old paths so a late request
    /// can neither be missed nor silently consumed by a stale transfer.
    pub(super) async fn commit_move(
        &self,
        tree: WorktreeId,
        new_path: &FilesystemPath,
        mut statements: Vec<WriteStatement>,
    ) -> Result<Vec<StatementResult>, SessionWorkingFolderError> {
        let pending = self
            .reads
            .read(ReadLength::Short, move |connection| {
                let mut query = connection.prepare_cached(SELECT_INTO_TREE_SQL)?;
                let rows =
                    query.query_map(named_params! { "@tree": tree.text().as_str() }, |row| {
                        Ok((
                            text_column(row, 0, |text| SessionId::new(&text))?,
                            row.get::<_, String>(1)?,
                        ))
                    })?;
                Ok::<_, SessionWorkingFolderError>(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        let target = text_binding("@tree", tree.text().as_str());
        statements.push(WriteStatement {
            sql: Cow::Borrowed(SELECT_INTO_TREE_SQL),
            bindings: StatementBindings::Named(vec![target.clone()]),
            expected_row_count: Some(pending.len()),
        });
        if pending.is_empty() {
            return Ok(self.writer.write(statements).await?);
        }
        let mut notices = Vec::with_capacity(pending.len());
        for (session_id, old_path) in pending {
            statements.push(WriteStatement {
                sql: Cow::Borrowed(REBASE_PENDING_SQL),
                bindings: StatementBindings::Named(vec![
                    text_binding("@session_id", session_id.text().as_str()),
                    text_binding("@old_path", &old_path),
                    text_binding("@path", new_path.as_str()),
                    target.clone(),
                ]),
                expected_row_count: Some(1),
            });
            notices.push((
                draft_pending_changed(session_id, Some(new_path.clone()), None)?,
                SessionEventLinkage {
                    transactional_prelude: std::mem::take(&mut statements),
                    ..SessionEventLinkage::default()
                },
            ));
        }
        let receipts = self
            .appender
            .append_together(notices)
            .await
            .map_err(SessionEventEmitError::from)?;
        Ok(receipts
            .into_iter()
            .next()
            .expect("the move has a notice")
            .prelude_results)
    }

    // Appends `event` after `prelude` in one write, under `append_hold` when given.
    async fn append_pending(
        &self,
        event: SessionEventDraft,
        prelude: Vec<WriteStatement>,
        append_hold: Option<&SessionAppendHold>,
        cancel_before_queue: Option<AppendCancellation>,
    ) -> Result<(), SessionEventAppendError> {
        let linkage = SessionEventLinkage {
            cancel_before_queue,
            transactional_prelude: prelude,
            ..SessionEventLinkage::default()
        };
        match append_hold {
            Some(hold) => self.appender.append_held(hold, event, linkage).await?,
            None => self.appender.append(event, linkage).await?,
        };
        Ok(())
    }
}

// `session.pendingWorkingFolder.changed` on the session's log, naming the move that waits now and
// the move a removed tree cleared, if that cleared it.
fn draft_pending_changed(
    session_id: SessionId,
    path: Option<FilesystemPath>,
    removed_tree_move: Option<FilesystemPath>,
) -> Result<SessionEventDraft, SessionEventEmitError> {
    let payload = SessionPendingWorkingFolderChangedPayload {
        session_id,
        pending_working_folder: path.map(|path| SessionPendingWorkingFolder { path }),
        removed_tree_move: removed_tree_move.map(|path| SessionRemovedTreeMove { path }),
    };
    Ok(SessionEventDraft::of_session(
        session_id,
        &SessionEvent::SessionPendingWorkingFolderChanged(payload),
    )?)
}
