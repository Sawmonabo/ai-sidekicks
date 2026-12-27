//! A terminal session's transcript read for the messages awaited in it: each line the appended
//! bytes complete read for the members a reply wait uses, and folded into what became of each
//! message, which started a turn, joined one under way, or has no record yet.

use std::cell::OnceCell;
use std::collections::HashSet;
use std::io;
use std::ops::ControlFlow;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sidekicks_provider::driver::session_messages::SessionWaitEnd;
use sidekicks_provider::lenient_json::{Lenient, LenientList, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_provider::port::session_message_reading_publisher::SessionMessageReading;
use uuid::Uuid;

use crate::session::conversation_file::lines::{ConversationLine, ConversationLines};
use crate::session::conversation_file::{
    ContentBlock, ConversationEntry, chain::active_chain, find_claude_conversation_file,
};

/// One transcript line as a reply wait reads it.
pub(super) struct TranscriptLine {
    entry: PeerEntry,
    // The line's text, kept for a `user` record no peer started, to ask whether a person wrote it.
    prompt_text: Option<String>,
    starts_turn: OnceCell<bool>,
}

// The members of a transcript entry a reply wait reads, each read leniently.
#[derive(Deserialize)]
struct PeerEntry {
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    entry_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    uuid: Option<String>,
    #[serde(rename = "parentUuid", default, deserialize_with = "read_lenient")]
    parent_uuid: Option<String>,
    #[serde(rename = "isSidechain", default, deserialize_with = "read_lenient")]
    is_sidechain: Option<bool>,
    #[serde(
        rename = "isApiErrorMessage",
        default,
        deserialize_with = "read_lenient"
    )]
    is_error: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    aborted: Option<bool>,
    #[serde(rename = "turnOrigin", default, deserialize_with = "read_lenient")]
    turn_origin: Option<String>,
    #[serde(rename = "mergedSendUuids", default, deserialize_with = "read_lenient")]
    merged_send_uuids: Option<LenientList<String>>,
    #[serde(default, deserialize_with = "read_lenient")]
    attachment: Option<PeerAttachment>,
    #[serde(default, deserialize_with = "read_lenient")]
    message: Option<PeerMessage>,
}

#[derive(Deserialize)]
struct PeerAttachment {
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    attachment_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    source_uuid: Option<String>,
}

#[derive(Deserialize)]
struct PeerMessage {
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    content: Option<LenientList<ContentBlock>>,
    #[serde(default, deserialize_with = "read_lenient")]
    stop_reason: Option<String>,
}

lenient_object!(PeerEntry, PeerAttachment, PeerMessage);

/// One message awaited in a transcript, and what its lines so far tell of it.
pub(super) struct AwaitedMessage {
    /// The transcript's length as the message was sent, where its records can first be.
    pub(super) start_offset: u64,
    // Whether its `Delivered` was published, so a read again publishes it once.
    is_delivered: bool,
    // The idle notice can beat the transcript's final writes.
    idle_notice: Option<String>,
    has_partial_line: bool,
    has_advanced: bool,
    turn: TurnReading,
}

// What the lines so far tell of one message.
enum TurnReading {
    // No record of it yet.
    Unseen,
    // It joined a turn under way, which answers it nothing.
    Absorbed,
    // It started a turn: the uuid of the record that started it, the ids of the turn's records,
    // and its last reply so far.
    Started {
        root_record: String,
        turn_ids: HashSet<Uuid>,
        reply: Option<Reply>,
    },
}

// One assistant message's text blocks, joined in order.
#[derive(Default)]
struct Reply {
    failure: Option<ReplyFailure>,
    ended: bool,
    has_tool_call: bool,
    message_id: Option<String>,
    text: Option<String>,
}

enum ReplyFailure {
    Api,
    Interrupted,
}

impl Reply {
    // Streamed text blocks normally have no stop reason. Thinking alone and a tool
    // call can both precede the answer, even when the idle notice has already arrived.
    fn is_complete(&self) -> bool {
        self.failure.is_some() || self.ended || (!self.has_tool_call && self.text.is_some())
    }
}

/// The transcript lines `chunk`, the transcript's next bytes handed to `lines`, completes; the
/// bytes before `lowest_start` are skipped unread.
pub(super) fn take_transcript_lines(
    lines: &mut ConversationLines,
    chunk: &[u8],
    lowest_start: u64,
) -> Vec<TranscriptLine> {
    let mut read = Vec::new();
    let _whole = lines.take::<PeerEntry>(chunk, lowest_start, |line| {
        read.push(transcript_line(line));
        ControlFlow::Continue(())
    });
    read
}

impl TranscriptLine {
    // Whether the line starts a turn of its own: a `user` record a peer started, or a person's
    // prompt.
    fn starts_turn(&self) -> bool {
        *self.starts_turn.get_or_init(|| {
            self.entry.entry_type.as_deref() == Some("user")
                && (self.entry.turn_origin.is_some()
                    || self.prompt_text.as_deref().is_some_and(is_person_prompt))
        })
    }
}

// Whether `text` is a person's prompt, as `ConversationEntry` reads one.
fn is_person_prompt(text: &str) -> bool {
    let mut deserializer = serde_json::Deserializer::from_str(text);
    ConversationEntry::read(&mut deserializer)
        .ok()
        .flatten()
        .is_some_and(|entry| entry.is_person_prompt())
}

// The line as a reply wait reads it, its text kept for a `user` record no peer started.
fn transcript_line(line: ConversationLine<'_, PeerEntry>) -> TranscriptLine {
    let entry = line.entry;
    let prompt_text = (entry.entry_type.as_deref() == Some("user") && entry.turn_origin.is_none())
        .then(|| line.text.to_owned());
    TranscriptLine {
        entry,
        prompt_text,
        starts_turn: OnceCell::new(),
    }
}

impl AwaitedMessage {
    /// A message sent when the transcript held `start_offset` bytes.
    pub(super) fn new(start_offset: u64) -> Self {
        Self {
            start_offset,
            is_delivered: false,
            idle_notice: None,
            has_partial_line: false,
            has_advanced: false,
            turn: TurnReading::Unseen,
        }
    }

    /// Forgets what the lines told, for a read again from the start offset; a `Delivered` already
    /// published stays so.
    pub(super) fn reread(&mut self) {
        self.turn = TurnReading::Unseen;
        self.has_partial_line = false;
        self.has_advanced = false;
    }

    /// A drain may stop between two writes of the same assistant record.
    pub(super) fn observe_tail(&mut self, lines: &ConversationLines) {
        self.has_partial_line = lines.has_partial_line();
    }

    // A later turn proves the previous one ended, including a turn without text.
    fn awaits_reply(&self) -> bool {
        !self.has_advanced
            && matches!(
                &self.turn,
                TurnReading::Started { reply, .. }
                    if self.has_partial_line || !reply.as_ref().is_some_and(Reply::is_complete)
            )
    }

    /// Keep the existing watch when idle arrived before a complete answer.
    pub(super) fn defer_idle(&mut self, notice: &str) -> bool {
        if self.awaits_reply() {
            self.idle_notice = Some(notice.to_owned());
            return true;
        }
        false
    }

    /// A parked idle notice can settle once the transcript catches up.
    pub(super) fn ready_notice(&mut self) -> Option<String> {
        if matches!(self.turn, TurnReading::Started { .. }) && !self.awaits_reply() {
            return self.idle_notice.take();
        }
        None
    }

    /// Folds `line` into what became of the message `message_id`: its own record, or a merged
    /// start naming it, starts its turn; a queued command naming it joins a turn under way; a
    /// record whose parent is in its turn joins it, unless it starts a turn of its own; a side
    /// chain's record is passed over. The `Delivered` the line first shows, if any.
    pub(super) fn fold(
        &mut self,
        message_id: &str,
        line: &TranscriptLine,
    ) -> Option<SessionMessageReading> {
        let entry = &line.entry;
        if self.has_advanced || entry.is_sidechain == Some(true) {
            return None;
        }
        let is_user = entry.entry_type.as_deref() == Some("user");
        let is_own_start = is_user
            && (entry.uuid.as_deref() == Some(message_id)
                || entry.merged_send_uuids.as_ref().is_some_and(|merged| {
                    merged.0.iter().any(|merged_id| merged_id == message_id)
                }));
        let is_queued = entry.entry_type.as_deref() == Some("attachment")
            && entry.attachment.as_ref().is_some_and(|attachment| {
                attachment.attachment_type.as_deref() == Some("queued_command")
                    && attachment.source_uuid.as_deref() == Some(message_id)
            });
        if is_own_start || is_queued {
            if !matches!(self.turn, TurnReading::Unseen) {
                return None;
            }
            self.turn = if is_own_start {
                TurnReading::Started {
                    // A start record with no uuid, which Claude Code always writes, names the
                    // message's own turn.
                    root_record: entry.uuid.clone().unwrap_or_else(|| message_id.to_owned()),
                    turn_ids: entry
                        .uuid
                        .as_deref()
                        .and_then(read_uuid)
                        .into_iter()
                        .collect(),
                    reply: None,
                }
            } else {
                TurnReading::Absorbed
            };
            return (!std::mem::replace(&mut self.is_delivered, true)).then(|| {
                SessionMessageReading::Delivered {
                    message_id: message_id.to_owned(),
                    turn_record: is_own_start
                        .then(|| entry.uuid.clone().unwrap_or_else(|| message_id.to_owned())),
                }
            });
        }
        let TurnReading::Started {
            turn_ids, reply, ..
        } = &mut self.turn
        else {
            return None;
        };
        let is_in_turn = entry
            .parent_uuid
            .as_deref()
            .and_then(read_uuid)
            .is_some_and(|parent| turn_ids.contains(&parent));
        if !is_in_turn {
            return None;
        }
        if line.starts_turn() {
            self.has_advanced = true;
            return None;
        }
        // A record already folded, as a read again over lines a watch folded meets it, adds
        // nothing more.
        if let Some(uuid) = entry.uuid.as_deref().and_then(read_uuid)
            && !turn_ids.insert(uuid)
        {
            return None;
        }
        if entry.entry_type.as_deref() == Some("assistant")
            && let Some(message) = &entry.message
        {
            if reply
                .as_ref()
                .is_some_and(|last| last.message_id != message.id)
            {
                *reply = None;
            }
            let last = reply.get_or_insert_with(|| Reply {
                message_id: message.id.clone(),
                ..Reply::default()
            });
            if entry.is_error == Some(true) {
                last.failure = Some(ReplyFailure::Api);
            } else if entry.aborted == Some(true) {
                last.failure.get_or_insert(ReplyFailure::Interrupted);
            }
            match message.stop_reason.as_deref() {
                Some("end_turn") => last.ended = true,
                Some("tool_use") => last.has_tool_call = true,
                _ => {}
            }
            for block in message.content.iter().flat_map(|blocks| &blocks.0) {
                match (block.block_type.as_deref(), block.text.as_deref()) {
                    (Some("tool_use"), _) => last.has_tool_call = true,
                    (Some("text"), Some(text)) => last.text.get_or_insert_default().push_str(text),
                    _ => {}
                }
            }
        }
        None
    }

    /// Idle and the reply can arrive in either order. Once both have arrived, publish
    /// the last reply, including a textless one. An absorbed message gets nothing more.
    pub(super) fn settle(self, message_id: String) -> Option<SessionMessageReading> {
        if self.awaits_reply() {
            return None;
        }
        match self.turn {
            TurnReading::Started {
                root_record,
                reply:
                    Some(Reply {
                        failure: Some(failure),
                        text,
                        ..
                    }),
                ..
            } => Some(SessionMessageReading::Failed {
                message_id,
                turn_record: root_record,
                notice: match failure {
                    ReplyFailure::Api => text.unwrap_or_default(),
                    ReplyFailure::Interrupted => {
                        "Claude Code stopped before finishing its reply.".to_owned()
                    }
                },
            }),
            TurnReading::Started {
                root_record, reply, ..
            } => Some(SessionMessageReading::Answered {
                message_id,
                turn_record: root_record,
                answer: reply
                    .and_then(|reply| reply.text)
                    .filter(|text| !text.is_empty()),
            }),
            TurnReading::Absorbed => None,
            TurnReading::Unseen => Some(SessionMessageReading::NotDelivered { message_id }),
        }
    }
}

fn read_uuid(text: &str) -> Option<Uuid> {
    Uuid::parse_str(text).ok()
}

/// An exact transcript observation, shared by native and distribution reads.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct TerminalReply {
    /// Reopen the append watch here so a write during the read is observed.
    pub(crate) start_length: u64,
    /// No answer yet when only the opening or a partial record has landed.
    pub(crate) end: Option<SessionWaitEnd>,
    /// A later prompt proves this turn has already ended.
    pub(crate) has_advanced: bool,
}

/// Follow the original home and active branch. An append can complete a split
/// record or change the file between the two passes over the active chain.
pub(crate) async fn read_terminal_turn(
    folder: &Path,
    session: &str,
    turn: &str,
) -> io::Result<TerminalReply> {
    let Some(file) = find_claude_conversation_file(folder, session).await? else {
        return Ok(TerminalReply::default());
    };
    let start_length = tokio::fs::metadata(&file).await?.len();
    if start_length == 0 {
        return Ok(TerminalReply::default());
    }
    match read_reply(&file, turn, start_length).await {
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(TerminalReply {
            start_length,
            ..TerminalReply::default()
        }),
        result => result,
    }
}

async fn read_reply(file: &Path, turn: &str, start_length: u64) -> io::Result<TerminalReply> {
    let mut awaited = AwaitedMessage::new(0);
    active_chain(file, None)
        .await?
        .visit(file, |_, text| {
            let Ok(entry) = serde_json::from_str::<PeerEntry>(text) else {
                return ControlFlow::Continue(());
            };
            let line = transcript_line(ConversationLine {
                entry,
                text,
                is_terminated: true,
            });
            if line.entry.is_sidechain == Some(true) {
                return ControlFlow::Continue(());
            }
            if line.starts_turn() && !matches!(awaited.turn, TurnReading::Unseen) {
                awaited.has_advanced = true;
                return ControlFlow::Break(());
            }
            let _read = awaited.fold(turn, &line);
            ControlFlow::Continue(())
        })
        .await?;
    let has_advanced = awaited.has_advanced;
    let end = match awaited.settle(turn.to_owned()) {
        Some(SessionMessageReading::Answered { answer, .. }) => Some(SessionWaitEnd::Finished {
            answer: answer.unwrap_or_default(),
        }),
        Some(SessionMessageReading::Failed { notice, .. }) => {
            Some(SessionWaitEnd::Failed { notice })
        }
        None => None,
        _ => Some(SessionWaitEnd::Failed {
            notice: "Claude Code has no record of that turn.".to_owned(),
        }),
    };
    Ok(TerminalReply {
        start_length,
        end,
        has_advanced,
    })
}
