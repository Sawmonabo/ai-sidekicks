//! The goal checks' outcomes on Claude Code, which never reach the stream: each is a `goal_status`
//! attachment Claude Code appends to the conversation file, `{"type":"attachment","attachment":
//! {"type":"goal_status",…}}`, read here from where the last read ended to the file's end, and
//! a fork's predecessor's collected by uuid through the fork point.

use std::collections::HashSet;
use std::io;
use std::ops::ControlFlow;
use std::path::Path;

use serde::Deserialize;
use sidekicks_provider::lenient_json::read_lenient;
use sidekicks_provider::lenient_object;
use sidekicks_std::missing_entry::MissingEntry;

use crate::session::conversation_file::lines::{ConversationLine, read_conversation_lines};

const GOAL_STATUS_ATTACHMENT_TYPE: &str = "goal_status";

/// One `goal_status` record: a set or a compaction's rewrite is a sentinel, unmet; a clear a
/// sentinel, met; a check's outcome met, unmet, or unmet and failed when the goal is impossible.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct GoalStatusRecord {
    /// Whether the goal reads met, or cleared on a sentinel.
    pub(crate) is_met: bool,
    /// Whether the check found the goal impossible.
    pub(crate) is_failed: bool,
    /// Whether the record marks a set, a clear or a compaction rather than a check's outcome.
    pub(crate) is_sentinel: bool,
    /// The goal's condition, where the record names it.
    pub(crate) condition: Option<String>,
    /// The check's reason for its outcome.
    pub(crate) reason: Option<String>,
    /// The entry's uuid, which a fork's copy of the entry keeps.
    pub(crate) uuid: Option<String>,
}

/// What one read of the conversation file's tail found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct GoalStatusTail {
    /// The `goal_status` records of the lines read, oldest first.
    pub(crate) records: Vec<GoalStatusRecord>,
    /// The offset after the last line read through its newline, where the next read starts.
    pub(crate) end: u64,
}

// The members of an entry the goal reads use.
#[derive(Deserialize)]
struct AttachmentEntry {
    #[serde(default, deserialize_with = "read_lenient")]
    attachment: Option<EntryAttachment>,
    #[serde(default, deserialize_with = "read_lenient")]
    uuid: Option<String>,
}

// An attachment's members as a `goal_status` one carries them, each read leniently.
#[derive(Deserialize)]
struct EntryAttachment {
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    attachment_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    met: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    failed: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    sentinel: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    condition: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    reason: Option<String>,
}

lenient_object!(AttachmentEntry, EntryAttachment);

/// Reads the conversation `file` from byte `from` to its end and keeps its `goal_status` records in
/// order; every other entry, a line past the ceiling and a last line not yet ended by its newline
/// are passed over, the last left for the next read. A file that does not exist reads no record,
/// `end` at `from`; any other open or read failure surfaces.
pub(crate) async fn read_goal_status_tail(file: &Path, from: u64) -> io::Result<GoalStatusTail> {
    let Some(opened) = tokio::fs::File::open(file).await.none_if_missing()? else {
        return Ok(GoalStatusTail {
            records: Vec::new(),
            end: from,
        });
    };
    let mut records = Vec::new();
    let end = read_conversation_lines::<AttachmentEntry>(opened, file, from, |line| {
        records.extend(read_goal_status_record(line));
        ControlFlow::Continue(())
    })
    .await?;
    Ok(GoalStatusTail { records, end })
}

/// The uuids of the `goal_status` records of the conversation `file` from its start through the
/// entry whose uuid is `message_uuid`, or through its end where no entry is; a file that does not
/// exist holds none. Fails as the file cannot be opened or read.
pub(crate) async fn goal_status_uuids_through(
    file: &Path,
    message_uuid: &str,
) -> io::Result<HashSet<String>> {
    let Some(opened) = tokio::fs::File::open(file).await.none_if_missing()? else {
        return Ok(HashSet::new());
    };
    let mut uuids = HashSet::new();
    read_conversation_lines::<AttachmentEntry>(opened, file, 0, |line| {
        let is_through = line.entry.uuid.as_deref() == Some(message_uuid);
        uuids.extend(read_goal_status_record(line).and_then(|record| record.uuid));
        if is_through {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .await?;
    Ok(uuids)
}

// The `goal_status` record `line` holds, where it is one and ended by its newline.
fn read_goal_status_record(
    line: ConversationLine<'_, AttachmentEntry>,
) -> Option<GoalStatusRecord> {
    let attachment = line.entry.attachment.filter(|_| line.is_terminated)?;
    (attachment.attachment_type.as_deref() == Some(GOAL_STATUS_ATTACHMENT_TYPE)).then(|| {
        GoalStatusRecord {
            is_met: attachment.met == Some(true),
            is_failed: attachment.failed == Some(true),
            is_sentinel: attachment.sentinel == Some(true),
            condition: attachment.condition,
            reason: attachment.reason,
            uuid: line.entry.uuid,
        }
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::io::Write;
    use std::path::Path;

    use serde_json::{Value, json};

    use super::GoalStatusRecord;

    /// A `goal_status` record with no uuid and no reason.
    pub(crate) fn record(
        is_met: bool,
        is_failed: bool,
        is_sentinel: bool,
        condition: Option<&str>,
    ) -> GoalStatusRecord {
        GoalStatusRecord {
            is_met,
            is_failed,
            is_sentinel,
            condition: condition.map(str::to_owned),
            reason: None,
            uuid: None,
        }
    }

    /// Appends `text` to the conversation `file`, making it where it is missing.
    pub(crate) fn append(file: &Path, text: &str) {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)
            .expect("the conversation opens")
            .write_all(text.as_bytes())
            .expect("the conversation is written");
    }

    /// A `goal_status` attachment entry `uuid` carrying `members`, on a line of its own.
    pub(crate) fn goal_status_line(uuid: &str, mut members: Value) -> String {
        members["type"] = json!("goal_status");
        format!(
            "{}\n",
            json!({"type": "attachment", "uuid": uuid, "attachment": members})
        )
    }
}
