//! Each change a Codex `fileChange` item makes, the lead's or a helper's, as the chat versions'
//! intake takes it: one call per change opens at the item's `item/started`, on the file the change
//! writes (a move's destination), and settles at its `item/completed` with what the change's
//! `diff` says the file now holds, or with no write. The progress diffs of
//! `item/fileChange/patchUpdated` are never read: Codex computes a patch before an approval wait,
//! so only the item's end says what was written. A call still open at its turn's terminal, the
//! process's end or the session's close settles unread, so no call holds its path's watch reports
//! for good. Opens go to the intake on the session's task, ahead of the frames after it; settles go
//! through the provider crate's settle queue, so no frame waits on a version's disk read or writes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::port::file_tool_write::settle_queue::open_file_tool_writes;
use sidekicks_provider::port::file_tool_write::{
    FileToolWriteClaim, FileToolWriteOpened, FileToolWriteOutcome, FileToolWriteSettled,
};
use sidekicks_provider::record_readers::read_non_empty_string;

use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::patches::{
    CodexFileMove, CodexPatchChangeKind, read_change_kind, strip_codex_move_suffix,
};
use crate::delivery::rows::CODEX_FAILED_ITEM_STATUSES;
use crate::exec_relay::RelayedFileChange;
use crate::session::state::CodexSessionRecord;
use crate::transport::socket::CODEX_MAX_RECEIVED_MESSAGE_BYTES;

/// The bytes of claimed file text the driver's settle queue holds at most: the largest message the
/// daemon reads from Codex, so a claim one item end carries is never refused for its size alone.
pub(crate) const CODEX_FILE_CHANGE_CLAIM_BYTES_BUDGET: usize = CODEX_MAX_RECEIVED_MESSAGE_BYTES;

// One change of a `fileChange` item, open on the chat versions' intake until the item ends.
struct CodexOpenFileChange {
    // The call's id: its item's id and the file it opened on, unique within the item.
    call_id: String,
    // The file the change writes: a move's destination, else the change's own path.
    path: PathBuf,
}

/// The calls one `fileChange` item opened, with the turn it ran in, by which its turn's terminal
/// settles them.
pub(crate) struct CodexOpenFileChanges {
    /// The turn the item ran in.
    turn_id: String,
    /// Each change's open call, in the item's order.
    changes: Vec<CodexOpenFileChange>,
    // Dropped at every settlement, including interruption and session shutdown.
    _relayed: Option<Arc<RelayedFileChange>>,
}

impl CodexFrameDelivery {
    /// Opens one call on the intake for each change the `fileChange` item `item_id` of turn
    /// `turn_id` starts, on the file it writes, and keeps them on `record` until the item ends. A
    /// change whose kind or path is not read opens nothing and is logged, and so does an item
    /// whose frame names no turn. The relay tracks the item independently of the intake.
    pub(crate) async fn open_file_changes(
        &self,
        record: &mut CodexSessionRecord,
        item: &Map<String, Value>,
        item_id: &str,
        turn_id: Option<&str>,
    ) {
        let file_tool_writes = &self.dependencies.file_tool_writes;
        if record
            .delivery
            .open_file_changes_by_item_id
            .contains_key(item_id)
        {
            return;
        }
        let session_id = record.session_id;
        let Some(turn_id) = turn_id else {
            tracing::warn!(
                %session_id,
                item_id,
                "a Codex file change's start names no turn, so its writes are left to the \
                 workspace's watch"
            );
            return;
        };
        let mut changes: Vec<CodexOpenFileChange> = Vec::new();
        let mut paths = Vec::new();
        for change in read_changes(item) {
            let Some(path) = read_opened_path(change) else {
                tracing::warn!(
                    %session_id,
                    item_id,
                    kind = ?change.get("kind"),
                    "a Codex file change has a kind or path the driver does not read, so its \
                     write is left to the workspace's watch"
                );
                continue;
            };
            // A move removes the old path as well as writing its destination.
            if let Some(source) = read_non_empty_string(change, "path")
                && path != std::path::Path::new(source)
            {
                paths.push(PathBuf::from(source));
            }
            paths.push(path.clone());
            let call_id = format!("{item_id}:{}", path.display());
            if changes.iter().all(|open| open.call_id != call_id) {
                changes.push(CodexOpenFileChange { call_id, path });
            }
        }
        if changes.is_empty() {
            return;
        }
        let relayed = record
            .service
            .exec_relay()
            .and_then(|relay| relay.track_file_change(session_id, item_id, paths));
        let opened = changes
            .iter()
            .map(|change| FileToolWriteOpened {
                session_id,
                call_id: change.call_id.clone(),
                path: change.path.clone(),
            })
            .collect();
        record.delivery.open_file_changes_by_item_id.insert(
            item_id.to_owned(),
            CodexOpenFileChanges {
                turn_id: turn_id.to_owned(),
                changes,
                _relayed: relayed,
            },
        );
        if file_tool_writes.port().is_some() {
            open_file_tool_writes(file_tool_writes, opened).await;
        }
    }

    /// Settles each call the `fileChange` item `item_id` opened, by `item`, its `item/completed`:
    /// `NotWritten` for an item declined or failed, else what each change's `diff` says, matched
    /// to its call by the file it opened on; a change the end no longer lists, or whose `diff` is
    /// not read, settles `Unread`.
    pub(crate) fn settle_file_changes(
        &self,
        record: &mut CodexSessionRecord,
        item: &Map<String, Value>,
        item_id: &str,
    ) {
        let Some(open) = record.delivery.open_file_changes_by_item_id.remove(item_id) else {
            return;
        };
        let session_id = record.session_id;
        let is_unwritten = item
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| CODEX_FAILED_ITEM_STATUSES.contains(&status));
        let mut outcome_by_path: HashMap<PathBuf, FileToolWriteOutcome> = HashMap::new();
        if !is_unwritten {
            for change in read_changes(item) {
                if let Some(path) = read_opened_path(change) {
                    outcome_by_path.insert(path, read_outcome(change));
                }
            }
        }
        for change in open.changes {
            let outcome = if is_unwritten {
                FileToolWriteOutcome::NotWritten
            } else {
                outcome_by_path
                    .remove(&change.path)
                    .unwrap_or(FileToolWriteOutcome::Unread)
            };
            self.hand_file_change_settle(change.settled(session_id, outcome));
        }
    }

    /// Settles `Unread` every call still open on `record`, as no item end will come for it: only
    /// those of turn `turn_id` at that turn's terminal, or all of them, at `None`, when the process
    /// ended or the session closed.
    pub(crate) fn settle_open_file_changes_unread(
        &self,
        record: &mut CodexSessionRecord,
        turn_id: Option<&str>,
    ) {
        let session_id = record.session_id;
        let open = &mut record.delivery.open_file_changes_by_item_id;
        let item_ids: Vec<String> = open
            .iter()
            .filter(|(_, changes)| turn_id.is_none_or(|turn_id| changes.turn_id == turn_id))
            .map(|(item_id, _)| item_id.clone())
            .collect();
        for changes in item_ids.iter().filter_map(|item_id| open.remove(item_id)) {
            for change in changes.changes {
                self.hand_file_change_settle(
                    change.settled(session_id, FileToolWriteOutcome::Unread),
                );
            }
        }
    }

    // Hands `settled` to the settle queue, which records it in the order handed and never makes
    // the frame wait; one the ended queue cannot take is logged there.
    fn hand_file_change_settle(&self, settled: FileToolWriteSettled) {
        if self.dependencies.file_tool_writes.port().is_some() {
            self.file_change_settles().hand(settled);
        }
    }
}

impl CodexOpenFileChange {
    // This call settled on `session_id` with `outcome`.
    fn settled(self, session_id: SessionId, outcome: FileToolWriteOutcome) -> FileToolWriteSettled {
        FileToolWriteSettled {
            session_id,
            call_id: self.call_id,
            path: self.path,
            outcome,
        }
    }
}

// The `changes` a `fileChange` item lists, each an object.
fn read_changes(item: &Map<String, Value>) -> impl Iterator<Item = &Map<String, Value>> {
    item.get("changes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
}

// The file a change writes: a move's destination, else its own `path`; `None` for a change with
// no path, or whose kind or move is not read.
fn read_opened_path(change: &Map<String, Value>) -> Option<PathBuf> {
    let path = read_non_empty_string(change, "path")?;
    match read_change_kind(change)? {
        CodexPatchChangeKind::Update(CodexFileMove::To(new_path)) => {
            Some(PathBuf::from(new_path.as_str()))
        }
        CodexPatchChangeKind::Update(CodexFileMove::Unreadable) => None,
        CodexPatchChangeKind::Add
        | CodexPatchChangeKind::Delete
        | CodexPatchChangeKind::Update(CodexFileMove::InPlace) => Some(PathBuf::from(path)),
    }
}

// What a change at its item's end says it left: an added file's whole content, an update's diff
// over the file, a move's diff over the file it came from, and no version for a removal, whatever
// its diff says; a kind or diff not read is `Unread`.
fn read_outcome(change: &Map<String, Value>) -> FileToolWriteOutcome {
    let diff = change.get("diff").and_then(Value::as_str);
    let patch = |base_path: Option<PathBuf>, unified_diff: &str| {
        FileToolWriteOutcome::Claimed(FileToolWriteClaim::Patch {
            base_path,
            unified_diff: unified_diff.to_owned(),
        })
    };
    match (read_change_kind(change), diff) {
        (Some(CodexPatchChangeKind::Delete), _) => FileToolWriteOutcome::NotWritten,
        (Some(CodexPatchChangeKind::Add), Some(diff)) => {
            FileToolWriteOutcome::Claimed(FileToolWriteClaim::Text(diff.to_owned()))
        }
        (Some(CodexPatchChangeKind::Update(CodexFileMove::InPlace)), Some(diff)) => {
            patch(None, diff)
        }
        (Some(CodexPatchChangeKind::Update(CodexFileMove::To(new_path))), Some(diff)) => {
            let source = read_non_empty_string(change, "path").map(PathBuf::from);
            patch(source, strip_codex_move_suffix(diff, new_path.as_str()))
        }
        (Some(CodexPatchChangeKind::Update(CodexFileMove::Unreadable)), _)
        | (
            Some(
                CodexPatchChangeKind::Add
                | CodexPatchChangeKind::Update(CodexFileMove::InPlace | CodexFileMove::To(_)),
            ),
            None,
        )
        | (None, _) => FileToolWriteOutcome::Unread,
    }
}

#[cfg(test)]
mod tests;
