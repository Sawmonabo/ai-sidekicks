//! Each write a Claude Code agent's own file tool makes, the lead's or a helper's, as the chat
//! versions' intake takes it: a `Write`, `Edit` or `NotebookEdit` call opens at its `tool_use` once
//! it names a path, and settles at its result with the text the result says the file now holds,
//! with no write, or unread. A call still open when its turn ends, an interrupt is answered or the
//! process ends settles unread, so no call holds its path's watch reports for good. Opens and
//! settles go to the intake through the provider crate's settle queue, and a call stays open
//! until its settle is recorded.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::lenient_json::read_lenient;
use sidekicks_provider::port::edit_checkpoint::{
    ConfirmedEdit, EditCaller, EditCheckpointRequest, EditReceipt, OriginalFile,
};
use sidekicks_provider::port::file_tool_write::settle_queue::{
    FileToolCall, FileToolSettleQueue, PendingFileToolWrite,
};
use sidekicks_provider::port::file_tool_write::{
    FileToolWriteClaim, FileToolWriteOutcome, FileToolWritePort,
};
use sidekicks_provider::record_readers::filter_non_empty;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::{oneshot, watch};

use crate::delivery::messages::ClaudeMessageFrame;
use crate::session::process::CLAUDE_OUTPUT_LINE_MAX_BYTES;

/// The bytes of claimed file text one session's settle queue holds at most, sized for an agent
/// writing files faster than the chat versions' intake records them: the longest output line
/// Claude Code's reader takes, so a claim one frame carries is never refused for its size alone.
pub(crate) const SETTLE_QUEUE_CLAIM_BYTES_BUDGET: usize = CLAUDE_OUTPUT_LINE_MAX_BYTES;

/// A Claude Code tool that writes one file and says in its result what the file then holds, and
/// whose result is read for that file's patch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeFileTool {
    /// Writes a whole file.
    Write,
    /// Replaces a string in a file.
    Edit,
    /// Changes one cell of a notebook.
    NotebookEdit,
}

// The members of a file tool's input a call opens on.
#[derive(Deserialize)]
struct ClaudeFileToolInput {
    #[serde(default, deserialize_with = "read_lenient")]
    file_path: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    notebook_path: Option<String>,
}

// A call the session opened, from its `tool_use` until the intake has recorded its settle.
enum ClaudeOpenFileToolWrite {
    // Opened on its path, awaiting its result.
    AwaitingResult {
        run: Option<RunId>,
        tool: ClaudeFileTool,
        call: FileToolCall,
        checkpoint: Option<PendingEdit>,
    },
    // Settled and handed to the intake, which has not yet recorded it.
    Recording(Option<(PathBuf, watch::Receiver<()>)>),
}

// This receiver belongs only to the opening present when the hook arrived.
// A delayed copy cannot attach to a later use of the same tool id.
struct PendingEdit {
    path: PathBuf,
    receipt: oneshot::Receiver<EditReceipt>,
}

/// The hook's slot, including earlier results already handed off for this path.
pub(crate) struct EditSlot {
    /// Hand the receipt to this call's result only after the hook lets it proceed.
    pub(crate) receipt: oneshot::Sender<EditReceipt>,
    /// Previous results on the same path that are still being recorded.
    pub(crate) earlier: Vec<watch::Receiver<()>>,
}

/// The file-tool calls of one session's process by `tool_use_id`, each open until the chat
/// versions' intake has recorded its settle through the session's settle queue, which holds at
/// most [`SETTLE_QUEUE_CLAIM_BYTES_BUDGET`] of claimed text.
pub(crate) struct ClaudeFileToolWrites {
    open: Arc<Mutex<HashMap<String, ClaudeOpenFileToolWrite>>>,
    settles: FileToolSettleQueue,
}

impl ClaudeFileToolWrites {
    /// Starts the settle queue to the intake `file_tool_writes`, with no call open; a call leaves
    /// once its settle is recorded.
    pub(crate) fn start(
        file_tool_writes: Arc<PortRegistration<Arc<dyn FileToolWritePort>>>,
    ) -> Self {
        let open = Arc::new(Mutex::new(HashMap::new()));
        let recorded_open = Arc::downgrade(&open);
        let settles = FileToolSettleQueue::start(
            file_tool_writes,
            SETTLE_QUEUE_CLAIM_BYTES_BUDGET,
            move |call_id| {
                if let Some(open) = recorded_open.upgrade() {
                    lock(&open).remove(call_id);
                }
            },
        );
        Self { open, settles }
    }

    /// Opens each file-tool call `frame`, an `assistant` frame, starts on `session_id` whose input
    /// names a path, read before the rows move the input off the frame; a call already open is
    /// not opened again.
    pub(crate) fn open_calls(
        &self,
        frame: &ClaudeMessageFrame,
        session_id: SessionId,
        run: Option<RunId>,
    ) -> Vec<PendingFileToolWrite> {
        let mut open = lock(&self.open);
        let mut opened = Vec::new();
        for (call_id, tool_name, input) in frame.tool_uses() {
            let Some(tool) = ClaudeFileTool::of(tool_name) else {
                continue;
            };
            if open.contains_key(call_id) {
                continue;
            }
            let Some(path) = input.and_then(|input| tool.read_path(input)) else {
                continue;
            };
            let Some((pending, call)) = self.settles.admit(session_id, &[call_id], &path) else {
                continue;
            };
            open.insert(
                call_id.to_owned(),
                ClaudeOpenFileToolWrite::AwaitingResult {
                    run,
                    tool,
                    call,
                    checkpoint: None,
                },
            );
            opened.push(pending);
        }
        opened
    }

    /// Reserve the live call before starting its pre-tool copy. A repeated
    /// hook cannot displace the original one.
    pub(crate) fn begin_edit(
        &self,
        expected: ClaudeFileTool,
        edit: &EditCheckpointRequest,
    ) -> Option<EditSlot> {
        let mut open = lock(&self.open);
        let ClaudeOpenFileToolWrite::AwaitingResult {
            tool,
            run,
            checkpoint,
            ..
        } = open.get_mut(edit.tool_call_id.as_ref()?.as_str())?
        else {
            return None;
        };
        if *tool != expected
            || checkpoint.is_some()
            || run.is_none_or(|run| edit.caller != EditCaller::Run(run))
        {
            return None;
        }
        let (sender, receipt) = oneshot::channel();
        *checkpoint = Some(PendingEdit {
            path: edit.path.clone(),
            receipt,
        });
        let earlier = open
            .values()
            .filter_map(|slot| match slot {
                ClaudeOpenFileToolWrite::Recording(Some((path, finished)))
                    if path == &edit.path =>
                {
                    Some(finished.clone())
                }
                ClaudeOpenFileToolWrite::AwaitingResult { .. }
                | ClaudeOpenFileToolWrite::Recording(_) => None,
            })
            .collect();
        Some(EditSlot {
            receipt: sender,
            earlier,
        })
    }

    /// Whether the call `call_id` is open and awaiting its result, so its result is read for its
    /// write.
    pub(crate) fn is_open(&self, call_id: &str, owner: Option<RunId>) -> bool {
        matches!(
            lock(&self.open).get(call_id),
            Some(ClaudeOpenFileToolWrite::AwaitingResult { run, .. }) if *run == owner
        )
    }

    // The call `call_id`'s tool and permit, the call now awaiting its record; `None` for a call
    // not awaiting its result.
    fn take_awaiting(
        &self,
        call_id: &str,
        owner: Option<RunId>,
        finished: watch::Receiver<()>,
    ) -> Option<(ClaudeFileTool, FileToolCall, Option<PendingEdit>)> {
        let mut open = lock(&self.open);
        let entry = open.get_mut(call_id)?;
        let recording = match entry {
            ClaudeOpenFileToolWrite::AwaitingResult {
                run, checkpoint, ..
            } if *run == owner => checkpoint
                .as_ref()
                .map(|pending| (pending.path.clone(), finished)),
            ClaudeOpenFileToolWrite::AwaitingResult { .. }
            | ClaudeOpenFileToolWrite::Recording(_) => return None,
        };
        match std::mem::replace(entry, ClaudeOpenFileToolWrite::Recording(recording)) {
            ClaudeOpenFileToolWrite::AwaitingResult {
                tool,
                call,
                checkpoint,
                ..
            } => Some((tool, call, checkpoint)),
            ClaudeOpenFileToolWrite::Recording(_) => None,
        }
    }

    /// Settles the open call `call_id` on `session_id` by its result and hands it to the intake's
    /// task: `NotWritten` for one Claude Code marked an error, `Unread` for one not alone in its
    /// frame, else what `tool_use_result`, the frame's structured result, says; one whose shape is
    /// not read is `Unread`, logged. A call not open settles nothing.
    pub(crate) fn settle_result(
        &self,
        session_id: SessionId,
        run: Option<RunId>,
        call_id: &str,
        is_error: bool,
        is_lone_result: bool,
        tool_use_result: Option<&Value>,
    ) {
        let (done, finished) = watch::channel(());
        let Some((tool, mut call, checkpoint)) = self.take_awaiting(call_id, run, finished) else {
            return;
        };
        let outcome = if is_error {
            FileToolWriteOutcome::NotWritten
        } else if !is_lone_result {
            // Claude Code carries a structured result only beside a lone tool result.
            FileToolWriteOutcome::Unread
        } else {
            tool_use_result
                .and_then(Value::as_object)
                .and_then(|result| tool.read_outcome(result))
                .unwrap_or_else(|| {
                    tracing::warn!(
                        %session_id,
                        tool_use_id = call_id,
                        tool = ?tool,
                        "a Claude Code file tool's result has no shape the driver reads, so its \
                         write is left to the workspace's watch"
                    );
                    FileToolWriteOutcome::Unread
                })
        };
        if let Some(pending) = checkpoint
            && let Some(result) = tool_use_result.and_then(Value::as_object)
            && let Some(path) = tool.result_path(result)
            && pending.path.as_os_str() == std::ffi::OsStr::new(path)
            && let Some(confirmed) = tool.confirmed(result, &outcome)
        {
            call.confirm_edit(pending.receipt, confirmed, done);
        }
        if !self.settles.hand(session_id, call, outcome) {
            lock(&self.open).remove(call_id);
        }
    }

    /// Settles each open call `frame`, a `user` frame of a helper's, answers, as
    /// [`Self::settle_result`] reads it.
    pub(crate) fn settle_results(
        &self,
        frame: &ClaudeMessageFrame,
        session_id: SessionId,
        run: Option<RunId>,
    ) {
        let results: Vec<(&str, bool)> = frame.tool_results().collect();
        let is_lone_result = results.len() == 1;
        for (call_id, is_error) in results {
            if !self.is_open(call_id, run) {
                continue;
            }
            let tool_use_result = (!is_error && is_lone_result)
                .then(|| frame.tool_use_result())
                .flatten()
                .and_then(|result| serde_json::from_str::<Value>(result.get()).ok());
            self.settle_result(
                session_id,
                run,
                call_id,
                is_error,
                is_lone_result,
                tool_use_result.as_ref(),
            );
        }
    }

    /// Settles every call on `session_id` still awaiting its result `Unread`, as no result will
    /// come for it.
    pub(crate) fn settle_all_unread(&self, session_id: SessionId) {
        let awaiting: Vec<(String, FileToolCall)> = {
            let mut open = lock(&self.open);
            open.iter_mut()
                .filter_map(|(call_id, entry)| {
                    if matches!(entry, ClaudeOpenFileToolWrite::Recording(_)) {
                        return None;
                    }
                    match std::mem::replace(entry, ClaudeOpenFileToolWrite::Recording(None)) {
                        ClaudeOpenFileToolWrite::AwaitingResult { call, .. } => {
                            Some((call_id.clone(), call))
                        }
                        ClaudeOpenFileToolWrite::Recording(_) => None,
                    }
                })
                .collect()
        };
        for (call_id, call) in awaiting {
            if !self
                .settles
                .hand(session_id, call, FileToolWriteOutcome::Unread)
            {
                lock(&self.open).remove(&call_id);
            }
        }
    }

    /// How many calls are open: awaiting their result, or settled and not yet recorded.
    #[cfg(test)]
    pub(crate) fn open_count(&self) -> usize {
        lock(&self.open).len()
    }

    /// The bytes of claimed text the settles handed and not yet recorded hold.
    #[cfg(test)]
    pub(crate) fn held_claim_bytes(&self) -> usize {
        self.settles.held_claim_bytes()
    }
}

impl ClaudeFileTool {
    /// The file tool Claude Code names `tool_name`; `None` for any other tool.
    pub(crate) fn of(tool_name: &str) -> Option<Self> {
        match tool_name {
            "Write" => Some(Self::Write),
            "Edit" => Some(Self::Edit),
            "NotebookEdit" => Some(Self::NotebookEdit),
            _ => None,
        }
    }

    /// The file a call of this tool names, from its input's `file_path` and `notebook_path`: a
    /// notebook's own `notebook_path`, any other tool's `file_path`, only when it has at least one
    /// character.
    pub(crate) fn select_path<'path>(
        self,
        file_path: Option<&'path str>,
        notebook_path: Option<&'path str>,
    ) -> Option<&'path str> {
        filter_non_empty(self.path_field(file_path, notebook_path))
    }

    /// Select the same field for a path and for its replacement in a held input.
    pub(super) fn path_field<T>(self, file_path: T, notebook_path: T) -> T {
        match self {
            Self::Write | Self::Edit => file_path,
            Self::NotebookEdit => notebook_path,
        }
    }

    /// The same tool-specific path identifies the patch and the file write.
    pub(super) fn result_path(self, result: &Map<String, Value>) -> Option<&str> {
        self.select_path(
            result.get("filePath").and_then(Value::as_str),
            result.get("notebook_path").and_then(Value::as_str),
        )
    }

    fn staged(self, result: &Map<String, Value>) -> bool {
        matches!(self, Self::Edit | Self::Write)
            && result.get("staged").and_then(Value::as_bool) == Some(true)
    }

    /// A staged write is waiting for review. A failed notebook edit names its error even
    /// when the tool result block does not flag the failure.
    pub(super) fn left_file_unchanged(self, result: &Map<String, Value>) -> bool {
        self.staged(result)
            || (self == Self::NotebookEdit
                && result
                    .get("error")
                    .and_then(Value::as_str)
                    .is_some_and(|error| !error.is_empty()))
    }

    // The file the call's raw input names. The input is untrusted provider output; every other
    // member, a written file's text among them, is skipped unread.
    fn read_path(self, input: &RawValue) -> Option<PathBuf> {
        let input = serde_json::from_str::<ClaudeFileToolInput>(input.get()).ok()?;
        self.select_path(input.file_path.as_deref(), input.notebook_path.as_deref())
            .map(PathBuf::from)
    }

    // A result that contradicts the kept original cannot authorize putting it back.
    fn confirmed(
        self,
        result: &Map<String, Value>,
        outcome: &FileToolWriteOutcome,
    ) -> Option<ConfirmedEdit> {
        if matches!(outcome, FileToolWriteOutcome::NotWritten) && self.staged(result) {
            return Some(ConfirmedEdit::Staged);
        }
        let FileToolWriteOutcome::Claimed(FileToolWriteClaim::Text(text)) = outcome else {
            return None;
        };
        let present = |key: &str| {
            let original = result.get(key)?.as_str()?;
            Some(OriginalFile::Present(
                Sha256::digest(original.as_bytes()).into(),
            ))
        };
        let original = match self {
            Self::Write => match result.get("type")?.as_str()? {
                "create" if result.get("originalFile")?.is_null() => OriginalFile::Absent,
                "update" => present("originalFile")?,
                _ => return None,
            },
            // Edit permits an empty old string for missing and empty
            // files alike. Only Write explicitly reports creation.
            Self::Edit => present("originalFile")?,
            Self::NotebookEdit => present("original_file")?,
        };
        Some(ConfirmedEdit::Written {
            digest: Sha256::digest(text.as_bytes()).into(),
            original: Some(original),
        })
    }

    // What the call's lone, unfailed result says it left, `None` for a shape none of these reads.
    fn read_outcome(self, result: &Map<String, Value>) -> Option<FileToolWriteOutcome> {
        let text = |member: &str| result.get(member).and_then(Value::as_str);
        if self.left_file_unchanged(result) {
            return Some(FileToolWriteOutcome::NotWritten);
        }
        let claimed = |text: String| FileToolWriteOutcome::Claimed(FileToolWriteClaim::Text(text));
        match self {
            Self::Write => {
                let content = text("content")?;
                // A result passed on from another process, or cut for its size, empties an
                // update's content beside no original, so it does not say what was written.
                let is_cut = content.is_empty()
                    && text("type") == Some("update")
                    && result.get("originalFile").is_some_and(Value::is_null);
                Some(if is_cut {
                    FileToolWriteOutcome::Unread
                } else {
                    claimed(content.to_owned())
                })
            }
            Self::Edit => {
                // No original when the file was too large to include.
                if result.get("originalFile").is_some_and(Value::is_null) {
                    return Some(FileToolWriteOutcome::Unread);
                }
                let original = text("originalFile")?;
                let (old, new) = (text("oldString")?, text("newString")?);
                // An empty old string replaces the whole file.
                if old.is_empty() {
                    return Some(claimed(new.to_owned()));
                }
                let is_replace_all =
                    result.get("replaceAll").and_then(Value::as_bool) == Some(true);
                // A short result can describe an arbitrarily large expansion. Check
                // the complete replacement before allocating its text.
                let count = if is_replace_all {
                    original.matches(old).count()
                } else {
                    usize::from(original.contains(old))
                };
                let size = original.len() - count * old.len();
                let size = size.saturating_add(count.saturating_mul(new.len()));
                if size > SETTLE_QUEUE_CLAIM_BYTES_BUDGET {
                    return Some(FileToolWriteOutcome::Unread);
                }
                let mut result = String::with_capacity(size);
                let mut offset = 0;
                for (start, _) in original.match_indices(old).take(count) {
                    result.push_str(&original[offset..start]);
                    result.push_str(new);
                    offset = start + old.len();
                }
                result.push_str(&original[offset..]);
                Some(claimed(result))
            }
            Self::NotebookEdit => {
                // A result passed on from another process empties the updated file.
                Some(match text("updated_file")? {
                    "" => FileToolWriteOutcome::Unread,
                    updated => claimed(updated.to_owned()),
                })
            }
        }
    }
}
