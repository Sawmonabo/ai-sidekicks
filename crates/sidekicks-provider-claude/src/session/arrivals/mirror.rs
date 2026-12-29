//! Select records written to this process's conversation. The file name corroborates
//! the native session and helper identities. Nothing here opens that path.

use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_std::mutex_lock::lock;
use uuid::Uuid;

use super::{ClaudeOwnDelivery, ClaudeSessionArrival, ClaudeSessionListener};
use crate::session::frame_observation::ClaudeStreamFrameRead;
use crate::session::state::ClaudeSessionRoutingBand;

mod compaction;
mod origin;
mod prompts;
mod request;
mod wakes;

pub(crate) use compaction::{HelperCompaction, HelperCompactions};
pub(crate) use origin::ProviderPrompt;
pub(crate) use request::MirroredRequest;
pub(crate) use wakes::BackgroundWake;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MirrorBatch<'a> {
    file_path: String,
    #[serde(borrow, deserialize_with = "read_entries")]
    entries: Vec<&'a RawValue>,
}

// Even a line of tiny JSON values must not allocate millions of pointers. Stop
// while decoding, before admitting any part of an incomplete batch.
fn read_entries<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<&'de RawValue>, D::Error> {
    struct Entries;

    impl<'de> Visitor<'de> for Entries {
        type Value = Vec<&'de RawValue>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a bounded array of transcript records")
        }

        fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Self::Value, S::Error> {
            let mut rows = Vec::new();
            while let Some(row) = seq.next_element()? {
                if rows.len() == 16_384 {
                    return Err(serde::de::Error::custom("transcript batch too large"));
                }
                rows.push(row);
            }
            Ok(rows)
        }
    }
    input.deserialize_seq(Entries)
}

// A helper file can begin with metadata lacking the ordinary row UUIDs and
// identifiers. Its checked filename and the exact launching call are required.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentMetadata<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    session_id: Option<&'a str>,
    agent_id: Option<&'a str>,
    is_sidechain: Option<bool>,
    parent_agent_id: &'a str,
    tool_use_id: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MirrorEntry<'a> {
    #[serde(skip)]
    raw: &'a str,
    #[serde(rename = "type")]
    kind: &'a str,
    subtype: Option<&'a str>,
    turn_origin: Option<&'a str>,
    session_id: &'a str,
    agent_id: Option<&'a str>,
    is_sidechain: Option<bool>,
    #[serde(default, deserialize_with = "read_uuid")]
    uuid: Option<Uuid>,
    #[serde(default, deserialize_with = "read_uuid")]
    parent_uuid: Option<Uuid>,
    #[serde(default)]
    is_compact_summary: bool,
    #[serde(borrow)]
    message: Option<Message<'a>>,
}

#[derive(Deserialize)]
struct Message<'a> {
    #[serde(borrow)]
    content: Option<&'a RawValue>,
}

// Validate the outer shape before a block gets a replay identity. A malformed
// copy must not silence a later valid forward of the same UUID.
#[derive(Deserialize)]
struct Block<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    id: Option<&'a str>,
    name: Option<&'a str>,
    tool_use_id: Option<&'a str>,
    #[serde(rename = "is_error")]
    _is_error: Option<bool>,
    #[serde(borrow)]
    input: Option<&'a RawValue>,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
    #[serde(borrow)]
    text: Option<&'a RawValue>,
    #[serde(borrow)]
    thinking: Option<&'a RawValue>,
}

impl Block<'_> {
    fn usable(&self, assistant: bool) -> bool {
        let string = |s: &RawValue| s.get().starts_with('"') && s.get().len() > 2;
        let valid_call = |s: &str| ToolCallId::new(s.to_owned()).is_ok();
        match self.kind {
            "text" => self.text.is_some_and(string),
            "thinking" => assistant && self.thinking.is_some_and(string),
            "tool_use" => {
                assistant
                    && self.id.is_some_and(valid_call)
                    && self
                        .name
                        .and_then(crate::delivery::messages::event_text)
                        .is_some()
                    && self.input.is_some_and(|input| input.get().starts_with('{'))
            }
            "tool_result" => {
                !assistant
                    && self.tool_use_id.is_some_and(valid_call)
                    && self
                        .content
                        .is_some_and(|content| content.get().starts_with(['"', '[']))
            }
            _ => false,
        }
    }
}

impl MirrorEntry<'_> {
    // Check the array length before the ordinary frame reader allocates an
    // owned block for each element. A receipt or usage update may lack blocks.
    fn usable_blocks(&self) -> Option<bool> {
        let Some(body) = self.message.as_ref().and_then(|msg| msg.content) else {
            return Some(false);
        };
        if body.get().starts_with('"') {
            return Some(false);
        }
        let blocks = read_entries(&mut serde_json::Deserializer::from_str(body.get())).ok()?;
        Some(
            !blocks.is_empty()
                && blocks.iter().all(|raw| {
                    serde_json::from_str::<Block>(raw.get())
                        .is_ok_and(|block| block.usable(self.kind == "assistant"))
                }),
        )
    }
}

fn read_uuid<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Uuid>, D::Error> {
    let Some(text) = Option::<&str>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let id = Uuid::parse_str(text).map_err(serde::de::Error::custom)?;
    if id.hyphenated().encode_lower(&mut Uuid::encode_buffer()) != text {
        return Err(serde::de::Error::custom("noncanonical transcript UUID"));
    }
    Ok(Some(id))
}

enum Transcript<'a> {
    Lead,
    Helper(&'a str),
}

impl<'a> Transcript<'a> {
    fn read(path: &'a str, session: &str) -> Option<Self> {
        let mut parts = path.rsplit(['/', '\\']);
        let stem = parts.next()?.strip_suffix(".jsonl")?;
        if stem == session {
            return Some(Self::Lead);
        }
        let helper = stem.strip_prefix("agent-")?;
        (!helper.is_empty() && parts.next() == Some("subagents") && parts.next() == Some(session))
            .then_some(Self::Helper(helper))
    }

    fn matches(&self, entry: &MirrorEntry<'_>) -> bool {
        match self {
            Self::Lead => {
                entry.agent_id.is_none()
                    && (entry.is_sidechain == Some(false)
                        || (entry.kind == "queue-operation" && entry.is_sidechain.is_none()))
            }
            Self::Helper(id) => entry.is_sidechain == Some(true) && entry.agent_id == Some(*id),
        }
    }
}

impl ClaudeSessionListener {
    fn read_fork_parent(&self, id: &str, raw: &RawValue) {
        if let Ok(metadata) = serde_json::from_str::<AgentMetadata>(raw.get())
            && metadata.kind == "agent_metadata"
            && metadata
                .session_id
                .is_none_or(|session| session == self.provider_session_id)
            && metadata.agent_id.is_none_or(|agent| agent == id)
            && metadata.is_sidechain != Some(false)
            && metadata.parent_agent_id != id
        {
            let pending = lock(&self.band).note_fork_parent(
                id,
                metadata.parent_agent_id,
                metadata.tool_use_id,
            );
            if let Some(frame) = pending {
                self.route_frame(frame);
            }
        }
    }

    pub(super) fn release_fork_entry(&self, raw: &str) {
        if let Ok(mut entry) = serde_json::from_str::<MirrorEntry>(raw) {
            entry.raw = raw;
            self.project_entry(&entry);
        }
    }

    pub(super) fn take_mirror(&self, text: &str) {
        let session = &self.provider_session_id;
        let Ok(batch) = serde_json::from_str::<MirrorBatch>(text) else {
            tracing::warn!(
                "invalid or oversized transcript batch skipped, some activity may be missing"
            );
            return;
        };
        if batch.file_path.len() > 32_768 {
            return;
        }
        let Some(transcript) = Transcript::read(&batch.file_path, session) else {
            return;
        };
        let mut final_text = None;
        for raw in batch.entries {
            if raw.get().len() > 2 * 1024 * 1024 {
                tracing::warn!("oversized transcript record skipped, some activity may be missing");
                continue;
            }
            if let Transcript::Helper(id) = &transcript
                && !lock(&self.band).owns_fork_helper(id)
            {
                self.read_fork_parent(id, raw);
            }
            let Ok(mut entry) = serde_json::from_str::<MirrorEntry>(raw.get()) else {
                continue;
            };
            if entry.session_id != session || !transcript.matches(&entry) {
                continue;
            }
            entry.raw = raw.get();
            if let (Some(id), Some(uuid)) = (entry.agent_id, entry.uuid) {
                if entry.kind == "attachment" {
                    if let Some(parent) = entry.parent_uuid {
                        lock(&self.band).hold_fork_entry(id, "", Some((uuid, parent, session)));
                    }
                } else if matches!(entry.kind, "assistant" | "user")
                    || entry.subtype == Some("compact_boundary")
                {
                    lock(&self.band).hold_fork_entry(id, entry.raw, None);
                }
            }
            if self.project_entry(&entry) {
                final_text = entry.agent_id;
            }
        }
        // Two final assistant blocks can share one batch. Deliver both before
        // the native notification of a helper woken after its command ended.
        if let Some(id) = final_text {
            let end = lock(&self.band).take_woken_end(Some(id));
            if let Some(end) = end {
                self.release_fork_end(end);
            }
        }
    }

    fn project_entry(&self, entry: &MirrorEntry<'_>) -> bool {
        let session = &self.provider_session_id;
        if entry.kind == "queue-operation" && entry.agent_id.is_none() {
            self.take_mirrored_wake(entry);
            return false;
        }
        let Some(uuid) = entry.uuid else { return false };
        let Some(has_blocks) = entry.usable_blocks() else {
            tracing::warn!("invalid transcript content skipped, some activity may be missing");
            return false;
        };
        let assistant = if entry.kind == "assistant" {
            let Some(parsed) = ClaudeStreamFrameRead::read(entry.raw) else {
                return false;
            };
            self.take_mirrored_request(entry, &parsed);
            Some(parsed)
        } else {
            None
        };
        let Some(id) = entry.agent_id else {
            if entry.kind == "user" && !entry.is_compact_summary {
                self.take_mirrored_user(entry, uuid);
            }
            return false;
        };
        if matches!(entry.kind, "user" | "assistant" | "attachment")
            || (entry.kind == "system" && entry.subtype == Some("compact_boundary"))
        {
            self.read_helper_compaction(id, uuid, entry);
        }
        if entry.is_compact_summary
            || !has_blocks
            || !matches!(entry.kind, "user" | "assistant")
            || !lock(&self.band).owns_fork_helper(id)
        {
            return false;
        }
        let Some(parsed) = assistant.or_else(|| ClaudeStreamFrameRead::read(entry.raw)) else {
            return false;
        };
        let final_text = parsed.final_assistant_text();
        let Some(mut row) = ClaudeSessionRoutingBand::read_mirror_frame(id, entry.raw, parsed)
        else {
            return false;
        };
        {
            let mut band = lock(&self.band);
            if !band.accepts_fork_row(session, &mut row) {
                return false;
            }
            if final_text
                && let Some(start) = band
                    .helper_tasks
                    .get_mut(id)
                    .and_then(|task| task.registered.as_mut())
            {
                start.final_text = true;
            }
        }
        if row.observation.source.has_content() || row.observation.message_usage.is_some() {
            self.route_frame(row);
        }
        final_text
    }
}
