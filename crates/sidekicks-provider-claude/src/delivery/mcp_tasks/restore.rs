//! What Claude Code keeps of its tool servers' background calls, beside the conversation's file in
//! `projects/<project>/<session>/mcp-tasks/`: a call's record `mcp-task-<id>.meta.json`, written
//! when the call moves to the background, and its saved ending `mcp-task-<id>.outcome.json`,
//! written as it ends, both naming the call by `toolUseId`. Claude Code deletes the record at the
//! ending and the saved ending once the model reads it, so a call with neither is not kept. Also
//! the store's entries a resume rebuilds the held calls through, from the session's log and these
//! files.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use sidekicks_contracts::event::declared_variants::ToolCallEndCause;
use sidekicks_contracts::mcp::server::{McpServerName, McpToolName};
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::lenient_json::{Lenient, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_std::missing_entry::MissingEntry;
use tokio::io::AsyncReadExt;

use super::{
    CallIdentity, CallOwner, ClaudeCallEvidence, ClaudeHeldCall, ClaudeHeldCallEnd,
    ClaudeToolServerTasks,
};
use crate::delivery::messages::{ClaudeOpenToolCall, ClaudeToolCallOutcome};
use crate::session::conversation_file::find_claude_conversation_file;
use crate::session::process::CLAUDE_OUTPUT_LINE_MAX_BYTES;
use crate::session::restart::ended_process::ClaudeEndedConversation;

/// The start of each kept file's name.
const KEPT_FILE_PREFIX: &str = "mcp-task-";

/// The end of a saved ending's file name.
const SAVED_ENDING_SUFFIX: &str = ".outcome.json";

/// The end of a record's file name.
const RECORD_SUFFIX: &str = ".meta.json";

// The members of a record or a saved ending that are read.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeKeptCallFile {
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    tool_use_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    status: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    status_message: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    server_name: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    tool_name: Option<String>,
}

lenient_object!(ClaudeKeptCallFile);

impl ClaudeKeptCallFile {
    // The ending a saved ending, `saved_ending` as written, records: `completed` with its message,
    // else the call's name and `completed`; `failed` the same way; `cancelled` stopped, with its
    // message or no body; none for any other status.
    fn ending(&mut self, saved_ending: Arc<str>) -> Option<ClaudeKeptCall> {
        let message = self
            .status_message
            .take()
            .filter(|message| !message.is_empty());
        let named = |ended: &str| {
            let server = self.server_name.as_deref().unwrap_or_default();
            let tool = self.tool_name.as_deref().unwrap_or_default();
            format!("{server}/{tool} {ended}")
        };
        let (outcome, text) = match self.status.as_deref()? {
            "completed" => (
                ClaudeToolCallOutcome::Completed,
                Some(message.unwrap_or_else(|| named("completed"))),
            ),
            "failed" => (
                ClaudeToolCallOutcome::Failed { end_cause: None },
                Some(message.unwrap_or_else(|| named("failed"))),
            ),
            "cancelled" => (
                ClaudeToolCallOutcome::Failed {
                    end_cause: Some(ToolCallEndCause::Stopped),
                },
                message,
            ),
            _ => return None,
        };
        Some(ClaudeKeptCall::Ended {
            outcome,
            text,
            saved_ending,
        })
    }
}

/// What Claude Code keeps of one held call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeKeptCall {
    /// Its saved ending: how it ended, its body and the file's JSON as Claude Code wrote it.
    Ended {
        /// How it ended.
        outcome: ClaudeToolCallOutcome,
        /// Its body, none for a call cancelled with no message.
        text: Option<String>,
        /// The saved ending's JSON as Claude Code wrote it, which the call's trace carries.
        saved_ending: Arc<str>,
    },
    /// Its record alone: the call survives, still running.
    Recorded,
    /// Retain the opening for recovery. The file cannot authorize a stop.
    Unconfirmed,
    /// Nothing.
    Unkept,
}

/// Why the daemon settles a held call with no process to follow it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeHeldCallSettle {
    /// The process ended while the daemon runs on, at an exit or before a resume, so a call its
    /// record keeps may still be restored.
    ProcessExit,
    /// The session closed, so no process restores a call again: one read as recorded, a kept
    /// file not yet readable among them, ends with the process too.
    SessionClose,
    /// The daemon restarted with no process of the session running, so a call its record keeps
    /// may still be restored, and one kept nowhere ended with the restart.
    Restart,
    /// The person stopped the service with no process of the session running, so a call its
    /// record keeps waits for the next resume, and one kept nowhere ended with the Stop.
    Stop,
}

impl ClaudeKeptCall {
    /// The saved ending's JSON as Claude Code wrote it, where one is kept.
    pub(crate) fn saved_ending(&self) -> Option<&str> {
        match self {
            Self::Ended { saved_ending, .. } => Some(saved_ending),
            Self::Recorded | Self::Unconfirmed | Self::Unkept => None,
        }
    }

    /// How the call ends once the process that held it is gone, settled for `settle`: as its saved
    /// ending says, else failed as ended with the process, or with the restart or the Stop after
    /// one, with no body; `None` when a process ended or the daemon restarted or stopped for a call
    /// read as recorded, which a later process may restore.
    pub(crate) fn into_end(
        self,
        settle: ClaudeHeldCallSettle,
    ) -> Option<(ClaudeToolCallOutcome, Option<String>)> {
        let ended_with_the_process = (
            ClaudeToolCallOutcome::Failed {
                end_cause: Some(ToolCallEndCause::ProcessExit),
            },
            None,
        );
        match self {
            Self::Ended { outcome, text, .. } => Some((outcome, text)),
            Self::Recorded | Self::Unconfirmed => match settle {
                ClaudeHeldCallSettle::ProcessExit
                | ClaudeHeldCallSettle::Restart
                | ClaudeHeldCallSettle::Stop => None,
                ClaudeHeldCallSettle::SessionClose => Some(ended_with_the_process),
            },
            Self::Unkept => match settle {
                ClaudeHeldCallSettle::ProcessExit | ClaudeHeldCallSettle::SessionClose => {
                    Some(ended_with_the_process)
                }
                ClaudeHeldCallSettle::Restart => Some((
                    ClaudeToolCallOutcome::Failed {
                        end_cause: Some(ToolCallEndCause::DaemonRestart),
                    },
                    None,
                )),
                ClaudeHeldCallSettle::Stop => Some((
                    ClaudeToolCallOutcome::Failed {
                        end_cause: Some(ToolCallEndCause::DaemonStop),
                    },
                    None,
                )),
            },
        }
    }
}

// A record and an outcome each name their own call. The ids decide the match, even if the
// optional display names are missing or malformed.
struct KeptIdentity {
    tool_use_id: String,
    names: Option<(McpServerName, McpToolName)>,
}

/// Claude Code's records and endings by filename task id, each naming its own tool call.
/// Incomplete files keep their task open while Claude Code still writes it.
#[derive(Default)]
pub(crate) struct ClaudeKeptCalls {
    endings: HashMap<String, (KeptIdentity, ClaudeKeptCall)>,
    recorded: HashMap<String, KeptIdentity>,
    unreadable_task_ids: HashSet<String>,
}

impl ClaudeKeptCalls {
    /// What is kept of the call `tool_use_id` of the task `task_id`: its saved ending first, then
    /// its record. An unreadable file preserves recovery without confirming ownership.
    pub(crate) fn call(&self, tool_use_id: &str, task_id: &str) -> ClaudeKeptCall {
        self.lookup(tool_use_id, task_id).0
    }

    /// Reads the same saved evidence for a row, filling only verified, missing heading facts.
    pub(crate) fn for_opening(
        &self,
        tool_use_id: &str,
        task_id: &str,
        opened: &mut ClaudeOpenToolCall,
    ) -> ClaudeKeptCall {
        let (call, identity) = self.lookup(tool_use_id, task_id);
        // The task and tool-use ids identify the saved call. Claude Code can spell both names
        // differently in its qualified id, which carries no evidence of their original spelling.
        if opened.is_mcp()
            && let Some((server, tool)) = identity.and_then(|id| id.names.as_ref())
        {
            opened.heading.saved_name(server, tool);
        }
        call
    }

    fn lookup(&self, tool_use_id: &str, task_id: &str) -> (ClaudeKeptCall, Option<&KeptIdentity>) {
        if let Some((identity, ending)) = self.endings.get(task_id)
            && identity.tool_use_id == tool_use_id
        {
            return (ending.clone(), Some(identity));
        }
        if self.unreadable_task_ids.contains(task_id) {
            return (ClaudeKeptCall::Unconfirmed, None);
        }
        if let Some(identity) = self.recorded.get(task_id)
            && identity.tool_use_id == tool_use_id
        {
            if self.endings.contains_key(task_id) {
                return (ClaudeKeptCall::Unconfirmed, None);
            }
            return (ClaudeKeptCall::Recorded, Some(identity));
        }
        (ClaudeKeptCall::Unkept, None)
    }
}

/// Where a session's process keeps its background calls: its config folder, where one is known,
/// and its conversation.
#[derive(Clone)]
pub(crate) struct ClaudeKeptCallsSource {
    config_folder: Option<PathBuf>,
    provider_session_id: String,
}

impl ClaudeKeptCallsSource {
    /// The calls the conversation `provider_session_id` keeps under `config_folder`.
    pub(crate) fn new(config_folder: Option<PathBuf>, provider_session_id: String) -> Self {
        Self {
            config_folder,
            provider_session_id,
        }
    }

    /// The calls `conversation` keeps, in the config folder its process's environment names.
    pub(crate) fn of_conversation(conversation: &ClaudeEndedConversation) -> Self {
        Self::new(
            conversation.host_config_folder(),
            conversation.provider_session_id.clone(),
        )
    }

    /// Reads what is kept now; nothing where no config folder is known. Fails as
    /// [`read_claude_kept_calls`] does.
    pub(crate) async fn read(&self) -> io::Result<ClaudeKeptCalls> {
        let Some(config_folder) = &self.config_folder else {
            return Ok(ClaudeKeptCalls::default());
        };
        read_claude_kept_calls(config_folder, &self.provider_session_id).await
    }
}

impl ClaudeToolServerTasks {
    /// Holds the call `tool_use_id` of the task `task_id`, rebuilt from the session's log, as a
    /// resumed process's record says it still runs, until its task's restored start or ending.
    pub(crate) fn hold_restored(
        &mut self,
        task_id: String,
        tool_use_id: String,
        opened: ClaudeOpenToolCall,
        confirmed: bool,
    ) {
        self.held.insert(
            task_id,
            ClaudeHeldCall {
                tool_use_id,
                opened,
                owner: CallOwner::Restored,
                evidence: ClaudeCallEvidence {
                    identity: if confirmed {
                        CallIdentity::Matched
                    } else {
                        CallIdentity::AwaitingTool
                    },
                    ..Default::default()
                },
                backgrounded: true,
            },
        );
    }

    /// Keeps the call `tool_use_id` of the task `task_id` settled, as the daemon settled it with no
    /// process, so a restored task's ending still closes it; kept oldest first, so past the cap the
    /// newest stay.
    pub(crate) fn keep_settled(
        &mut self,
        task_id: String,
        tool_use_id: String,
        opened: ClaudeOpenToolCall,
    ) {
        self.settled.push(
            task_id,
            ClaudeHeldCall {
                tool_use_id,
                opened,
                owner: CallOwner::Restored,
                evidence: ClaudeCallEvidence {
                    identity: CallIdentity::AwaitingTool,
                    ..Default::default()
                },
                backgrounded: true,
            },
        );
    }

    /// The ends of the held calls of `task_ids` the resumed process did not restore, each failed
    /// as ended with the process, with no body, and settled; a task no longer held is passed over.
    pub(crate) fn end_unrestored<'a>(
        &mut self,
        task_ids: impl Iterator<Item = &'a str>,
    ) -> Vec<ClaudeHeldCallEnd> {
        task_ids
            .filter_map(|task_id| {
                let call = self.held.remove(task_id)?;
                let outcome = ClaudeToolCallOutcome::Failed {
                    end_cause: Some(ToolCallEndCause::ProcessExit),
                };
                Some(self.settle(task_id.to_owned(), call, outcome, None))
            })
            .collect()
    }
}

/// Reads what Claude Code keeps of the conversation `provider_session_id`'s background calls
/// under `config_folder`. Missing files are skipped. A malformed file keeps its task
/// available for recovery without confirming ownership. Fails with `InvalidData` for a file
/// past the output line ceiling, and with any other read failure.
pub(crate) async fn read_claude_kept_calls(
    config_folder: &Path,
    provider_session_id: &str,
) -> io::Result<ClaudeKeptCalls> {
    let mut kept = ClaudeKeptCalls::default();
    let Some(conversation_file) =
        find_claude_conversation_file(config_folder, provider_session_id).await?
    else {
        return Ok(kept);
    };
    let folder = conversation_file
        .with_file_name(provider_session_id)
        .join("mcp-tasks");
    let Some(mut entries) = tokio::fs::read_dir(&folder).await.none_if_missing()? else {
        return Ok(kept);
    };
    while let Some(entry) = entries.next_entry().await? {
        let file_name = entry.file_name();
        let Some(name) = file_name
            .to_str()
            .and_then(|name| name.strip_prefix(KEPT_FILE_PREFIX))
        else {
            continue;
        };
        let (task_id, is_saved_ending) = match (
            name.strip_suffix(SAVED_ENDING_SUFFIX),
            name.strip_suffix(RECORD_SUFFIX),
        ) {
            (Some(task_id), _) => (task_id, true),
            (None, Some(task_id)) => (task_id, false),
            (None, None) => continue,
        };
        if task_id.is_empty() {
            continue;
        }
        let path = entry.path();
        let Some((text, file)) = read_kept_file(&path).await? else {
            continue;
        };
        let Some((tool_use_id, mut file)) = file.and_then(|mut file| {
            if file.task_id.as_deref().is_some_and(|id| id != task_id) {
                return None;
            }
            let tool_use_id = file.tool_use_id.take().filter(|id| !id.is_empty())?;
            Some((tool_use_id, file))
        }) else {
            tracing::warn!(
                path = %path.display(),
                "a kept file of a Claude Code background call could not be read as a call's \
                 record or ending, so its task reads as still running"
            );
            kept.unreadable_task_ids.insert(task_id.to_owned());
            continue;
        };
        // An incomplete outcome still names its owner. It cannot prove a running
        // task or let an older record authorize a stop under the same filename.
        let ending =
            is_saved_ending.then(|| file.ending(text).unwrap_or(ClaudeKeptCall::Unconfirmed));
        let identity = KeptIdentity {
            tool_use_id,
            names: file
                .server_name
                .zip(file.tool_name)
                .and_then(|(server, tool)| {
                    Some((
                        McpServerName::new(server).ok()?,
                        McpToolName::new(tool).ok()?,
                    ))
                }),
        };
        if let Some(ending) = ending {
            kept.endings.insert(task_id.to_owned(), (identity, ending));
        } else {
            kept.recorded.insert(task_id.to_owned(), identity);
        }
    }
    Ok(kept)
}

// One kept file, read whole: its text as decoded and its members, none for one that is no JSON
// object; `None` for one gone before its read.
async fn read_kept_file(path: &Path) -> io::Result<Option<(Arc<str>, Option<ClaudeKeptCallFile>)>> {
    let Some(file) = tokio::fs::File::open(path).await.none_if_missing()? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(CLAUDE_OUTPUT_LINE_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > CLAUDE_OUTPUT_LINE_MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "a kept file of a Claude Code background call passed {} bytes: {}",
                CLAUDE_OUTPUT_LINE_MAX_BYTES,
                path.display()
            ),
        ));
    }
    let text: Arc<str> = Arc::from(decode_inbound_json(&bytes));
    let mut reader = serde_json::Deserializer::from_str(&text);
    let file = ClaudeKeptCallFile::read(&mut reader)
        .ok()
        .flatten()
        .filter(|_| reader.end().is_ok());
    Ok(Some((text, file)))
}
