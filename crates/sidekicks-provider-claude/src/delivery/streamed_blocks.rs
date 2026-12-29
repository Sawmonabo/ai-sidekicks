//! The text and thinking Claude Code streams while it writes a response, as `stream_event` frames
//! under `--include-partial-messages`: each block's pieces go out as stored pieces of its message,
//! and the block's assistant frame, before or after the block's stop, sends what the pieces have
//! not yet carried. A response Claude Code cut short drops what still waits of the blocks it will
//! never finish. Each piece names its block by its index and by the response under its message's
//! id it came in, since Claude Code can send a second response under an id it already sent. The
//! frames are untrusted, so each member is read leniently.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::num::NonZeroUsize;

use lru::LruCache;
use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::event::declared_variants::{ProviderBlock, RunAgentOutputPayload};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::turn::TurnUsageUpdate;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::streamed_text::{
    StreamedText, StreamedTextCompletion, StreamedTextPiece,
};
use sidekicks_provider::lenient_json::read_lenient;
use sidekicks_provider::lenient_object;
use sidekicks_provider::run::delivery::LateAppendableRow;
use tokio::time::Instant;
use uuid::Uuid;

use crate::DESCRIPTOR;
use crate::delivery::messages::{ClaudeMessageBody, ClaudeMessageFrame, ClaudeMessageRow};
use crate::delivery::run_readings::ClaudeRow;
use crate::delivery::turn_readings::ClaudeTurnReadings;

/// The run a streamed block's rows belong to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeStreamedRun {
    /// The session.
    pub(crate) session_id: SessionId,
    /// The run.
    pub(crate) run_id: RunId,
}

/// A streamed block's key, which names the events its pieces are written as: its response's API
/// message id, which response under that id it is, and its index in that response.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ClaudeStreamedBlockKey {
    /// The response's API message id.
    pub(crate) message_id: String,
    /// Which response under the id it is, from 1.
    pub(crate) attempt: u64,
    /// The block's index in the response.
    pub(crate) block_index: u64,
}

/// One stored piece of a streamed block, as the row it is written as, under the block's key.
pub(crate) struct ClaudeStreamedPiece {
    /// The block's key.
    pub(crate) block_key: ClaudeStreamedBlockKey,
    /// The row, its body the piece.
    pub(crate) row: ClaudeMessageRow,
}

/// Whether a streamed block is a reply's text or its thinking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProseKind {
    /// A reply's text.
    Text,
    /// Its thinking.
    Thinking,
}

/// The row a streamed block's pieces are written as, without its body.
#[derive(Clone)]
struct ProseRow {
    kind: ProseKind,
    payload: RunAgentOutputPayload,
}

/// What one `stream_event` frame says, naming the response by its API message id, the
/// `message.id` its assistant frames carry.
pub(crate) enum ClaudeStreamEvent {
    /// A response under the id opened.
    MessageStarted {
        /// An unidentified start still ends the prior retry and clears its stream identity.
        message_id: Option<String>,
    },
    /// A block of the response opened.
    BlockStarted {
        /// The response's API message id.
        message_id: String,
        /// The block's index in the response.
        block_index: u64,
    },
    /// A piece of a text or thinking block.
    ProsePiece {
        /// The response's API message id.
        message_id: String,
        /// The block's index in the response.
        block_index: u64,
        /// Whether the block is text or thinking.
        kind: ProseKind,
        /// The piece's text.
        piece: String,
    },
    /// Cumulative output count on a message delta.
    OutputTokens {
        /// Message carrying this reading.
        message_id: String,
        /// Tokens received so far.
        count: u64,
    },
    /// The response ended.
    MessageStopped {
        /// The response's API message id.
        message_id: String,
        /// The index from which the response's blocks will never get an assistant frame.
        abandoned_from_index: Option<u64>,
    },
}

#[derive(Deserialize)]
struct StreamEventFrame {
    #[serde(default, deserialize_with = "read_lenient")]
    api_message_id: Option<String>,
    #[serde(default)]
    parent_tool_use_id: Option<serde::de::IgnoredAny>,
    #[serde(default, deserialize_with = "read_lenient")]
    event: Option<StreamEvent>,
    // Claude Code puts the cut-short blocks beside the event, on the frame itself.
    #[serde(default, deserialize_with = "read_lenient")]
    abandoned_blocks: Option<AbandonedBlocks>,
}

#[derive(Deserialize)]
struct StreamEvent {
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    event_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    message: Option<StreamMessage>,
    #[serde(default, deserialize_with = "read_lenient")]
    usage: Option<StreamUsage>,
    #[serde(default)]
    index: Option<Value>,
    #[serde(default, deserialize_with = "read_lenient")]
    delta: Option<StreamDelta>,
}

#[derive(Deserialize)]
struct StreamMessage {
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
}

#[derive(Deserialize)]
struct StreamUsage {
    #[serde(default, deserialize_with = "read_lenient")]
    output_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct StreamDelta {
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    delta_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    text: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    thinking: Option<String>,
}

#[derive(Deserialize)]
struct AbandonedBlocks {
    #[serde(default)]
    from_block_index: Option<Value>,
}

lenient_object!(
    StreamEventFrame,
    StreamEvent,
    StreamDelta,
    StreamMessage,
    StreamUsage,
    AbandonedBlocks
);

/// Where an assistant frame's blocks sit in their response.
pub(crate) enum ClaudeFrameBlocks {
    /// The frame finishes the block its response last started.
    Started(ClaudeStreamedBlockKey),
    /// The frame finishes no started block: its blocks come after the `offset` blocks the earlier
    /// frames of response `attempt` carried.
    Unstarted {
        /// How many blocks the earlier frames of the response carried.
        offset: u64,
        /// The response, from 1.
        attempt: u64,
    },
}

/// Which response under each API message id is streaming and the block it last started, as one
/// process's `stream_event` frames say, and how many blocks each response's frames carried.
#[derive(Debug, Default)]
pub(crate) struct ClaudeStreamedResponses {
    // Frames without an envelope id may follow an identified message_start. Never infer
    // their owner from an assistant frame or a forwarded helper response.
    open_message: Option<String>,
    // Which response under each id is streaming, from 1: a `message_start` under an id already
    // seen opens the id's next response, as Claude Code may send two under one id.
    attempt_by_message: HashMap<String, u64>,
    // The key of the block each response last started, kept past the block's stop until an
    // assistant frame finishes it, whichever of the two comes first.
    started_block_by_message: HashMap<String, ClaudeStreamedBlockKey>,
    // The ids whose response a `message_stop` closed and no `message_start` has reopened.
    closed_messages: HashSet<String>,
    // The response each id's last frame belonged to and how many blocks its frames carried.
    carried_blocks_by_message: HashMap<String, (u64, u64)>,
}

/// The blocks one session's process is streaming, from their first piece to their turn's end.
pub(crate) struct ClaudeStreamedBlocks {
    text: StreamedText<ClaudeStreamedBlockKey>,
    responses: ClaudeStreamedResponses,
    // The row each streamed block's pieces are written as, by its key.
    prose_rows: HashMap<ClaudeStreamedBlockKey, ProseRow>,
    // The streamed blocks of each response no assistant frame has finished yet.
    unfinished_blocks_by_message: HashMap<String, BTreeSet<u64>>,
    // The key of the block each assistant frame of the open turn finished, by the frame's uuid.
    block_key_by_message_uuid: HashMap<String, ClaudeStreamedBlockKey>,
    // A background helper can outlive a lead turn.
    forwarded: Option<Box<ForwardedBlocks>>,
}

// Claude Code forwards whole helper blocks. Sibling frames share a response id but
// have distinct UUIDs. Keep only recent positions, never the text itself.
const RECENT_BLOCKS: NonZeroUsize = NonZeroUsize::new(256).expect("256 is nonzero");

struct ForwardedBlocks {
    seen: LruCache<(RunId, Uuid), ()>,
    positions: ClaudeBlockPositions,
}

impl Default for ForwardedBlocks {
    fn default() -> Self {
        Self {
            seen: LruCache::new(RECENT_BLOCKS),
            positions: ClaudeBlockPositions::default(),
        }
    }
}

/// Whole assistant frames from a helper or a conversation file may carry only part of
/// their message. Keep a bounded count of native blocks per response, including tools.
pub(crate) struct ClaudeBlockPositions {
    positions: LruCache<(RunId, FreeFormText<EVENT_FIELD_MAX_LEN>), u64>,
}

impl Default for ClaudeBlockPositions {
    fn default() -> Self {
        Self {
            positions: LruCache::new(RECENT_BLOCKS),
        }
    }
}

impl ClaudeBlockPositions {
    /// Place this frame's prose after every preceding sibling block under the same message.
    pub(crate) fn stamp(
        &mut self,
        run: RunId,
        frame: &ClaudeMessageFrame,
        rows: Vec<ClaudeMessageRow>,
    ) -> Vec<ClaudeMessageRow> {
        let Some(message_id) = frame
            .provider_message_id()
            .and_then(|id| FreeFormText::new(id.to_owned()).ok())
        else {
            return rows;
        };
        let carried = self.positions.get_or_insert_mut((run, message_id), || 0);
        let offset = *carried;
        *carried += frame.block_count();
        rows.into_iter()
            .map(|row| stamp_block(row, offset, 1))
            .collect()
    }
}

impl ClaudeStreamedResponses {
    /// Resolve each frame once for both the live session and one-turn readers.
    pub(crate) fn observe(&mut self, text: &str) -> Option<ClaudeStreamEvent> {
        let frame: StreamEventFrame = serde_json::from_str(text).ok()?;
        let event = read_stream_event(frame, &mut self.open_message)?;
        match &event {
            ClaudeStreamEvent::MessageStarted {
                message_id: Some(message_id),
            } => {
                *self
                    .attempt_by_message
                    .entry(message_id.clone())
                    .or_default() += 1;
                // A block the response before left unfinished gets no frame of this one.
                self.started_block_by_message.remove(message_id);
                self.closed_messages.remove(message_id);
            }
            ClaudeStreamEvent::BlockStarted {
                message_id,
                block_index,
            } => {
                let key = ClaudeStreamedBlockKey {
                    message_id: message_id.clone(),
                    attempt: self.attempt_of(message_id),
                    block_index: *block_index,
                };
                self.started_block_by_message
                    .insert(message_id.clone(), key);
            }
            ClaudeStreamEvent::MessageStopped { message_id, .. } => {
                self.closed_messages.insert(message_id.clone());
            }
            ClaudeStreamEvent::MessageStarted { message_id: None }
            | ClaudeStreamEvent::ProsePiece { .. }
            | ClaudeStreamEvent::OutputTokens { .. } => {}
        }
        Some(event)
    }

    /// The response under `message_id` streaming now, from 1; one whose `message_start` was
    /// missed is the first.
    pub(crate) fn attempt_of(&self, message_id: &str) -> u64 {
        self.attempt_by_message
            .get(message_id)
            .copied()
            .unwrap_or(1)
    }

    /// Where the blocks of the assistant frame now arriving under `message_id`, holding
    /// `block_count` blocks, sit: the block its response last started, or, where none started since
    /// the last frame, after what the response's earlier frames carried. A frame of no started
    /// block under an id a `message_stop` closed opens the id's next response.
    pub(crate) fn take_frame(&mut self, message_id: &str, block_count: u64) -> ClaudeFrameBlocks {
        let started = self.started_block_by_message.remove(message_id);
        let attempt = if let Some(key) = &started {
            key.attempt
        } else {
            if self.closed_messages.remove(message_id) {
                let next = self.attempt_of(message_id) + 1;
                self.attempt_by_message.insert(message_id.to_owned(), next);
            }
            self.attempt_of(message_id)
        };
        let carried = self
            .carried_blocks_by_message
            .entry(message_id.to_owned())
            .or_insert((attempt, 0));
        if carried.0 != attempt {
            *carried = (attempt, 0);
        }
        let offset = carried.1;
        carried.1 += block_count;
        match started {
            Some(key) => ClaudeFrameBlocks::Started(key),
            None => ClaudeFrameBlocks::Unstarted { offset, attempt },
        }
    }

    /// Forgets every response.
    fn clear(&mut self) {
        self.open_message = None;
        self.attempt_by_message.clear();
        self.started_block_by_message.clear();
        self.closed_messages.clear();
        self.carried_blocks_by_message.clear();
    }
}

impl ClaudeStreamedBlocks {
    /// No block streamed yet.
    pub(crate) fn new() -> Self {
        Self {
            text: StreamedText::default(),
            responses: ClaudeStreamedResponses::default(),
            prose_rows: HashMap::new(),
            unfinished_blocks_by_message: HashMap::new(),
            block_key_by_message_uuid: HashMap::new(),
            forwarded: None,
        }
    }

    /// Buffer each prose delta until the session timer fires. The working line receives
    /// cumulative token counts immediately under the same response identity.
    pub(super) fn observe(
        &mut self,
        frame: &str,
        run: ClaudeStreamedRun,
        provider_account_id: &ProviderAccountId,
        now: Instant,
        readings: &mut ClaudeTurnReadings,
    ) -> Option<TurnUsageUpdate> {
        match self.responses.observe(frame)? {
            ClaudeStreamEvent::MessageStarted { .. } => {
                readings.clear_request();
                None
            }
            ClaudeStreamEvent::BlockStarted { .. } => None,
            ClaudeStreamEvent::OutputTokens { message_id, count } => {
                readings.observe_output_tokens(message_id, count)
            }
            ClaudeStreamEvent::ProsePiece {
                message_id,
                block_index,
                kind,
                piece,
            } => {
                let provider_message_id =
                    FreeFormText::<EVENT_FIELD_MAX_LEN>::new(message_id.clone()).ok()?;
                let key = ClaudeStreamedBlockKey {
                    attempt: self.responses.attempt_of(&message_id),
                    message_id: message_id.clone(),
                    block_index,
                };
                self.unfinished_blocks_by_message
                    .entry(message_id)
                    .or_default()
                    .insert(block_index);
                self.prose_rows
                    .entry(key.clone())
                    .or_insert_with(|| ProseRow {
                        kind,
                        payload: RunAgentOutputPayload {
                            session_id: run.session_id,
                            provider_message_id,
                            content_type: None,
                            run_id: run.run_id,
                            provider_block: key.provider_block(),
                            origin: None,
                            source_epoch: None,
                            source_position: None,
                            content_length: None,
                            content_encoding: None,
                        },
                    });
                let _deadline = self.text.append(&key, &run.run_id.to_string(), &piece, now);
                None
            }
            ClaudeStreamEvent::MessageStopped {
                message_id,
                abandoned_from_index,
            } => {
                self.drop_abandoned(
                    run.session_id,
                    provider_account_id,
                    &message_id,
                    abandoned_from_index,
                );
                None
            }
        }
    }

    /// The earliest deadline a waiting piece goes out by.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.text.next_deadline()
    }

    /// The pieces whose interval has passed by `now`.
    pub(crate) fn due(&mut self, now: Instant) -> Vec<ClaudeStreamedPiece> {
        let pieces = self.text.due(now);
        self.rows_of(pieces)
    }

    /// Place forwarded blocks on the bound helper run. Tool rows have their own
    /// opening and settlement checks even when a frame repeats.
    pub(super) fn finish_helper(
        &mut self,
        run: RunId,
        frame: &ClaudeMessageFrame,
        mut rows: Vec<ClaudeMessageRow>,
    ) -> Vec<ClaudeMessageRow> {
        let forwarded = self.forwarded.get_or_insert_default();
        if frame.is_replay()
            || frame
                .uuid()
                .and_then(|id| Uuid::parse_str(id).ok())
                .is_some_and(|uuid| forwarded.seen.put((run, uuid), ()).is_some())
        {
            rows.retain(|row| {
                !matches!(
                    row.row,
                    ClaudeRow::Thinking(_)
                        | ClaudeRow::Late(LateAppendableRow::AgentMessageSent(_))
                )
            });
            return rows;
        }
        forwarded.positions.stamp(run, frame, rows)
    }

    /// Finishes, with an assistant frame's text or thinking `rows`, the block it was streamed as:
    /// answers the pieces that carry what the streamed ones did not, and the frame's rows that
    /// streamed as no block. A final text that does not begin with what streamed is recorded, the
    /// streamed pieces standing, under `provider_account_id`'s account.
    pub(crate) fn finish(
        &mut self,
        frame: &ClaudeMessageFrame,
        rows: Vec<ClaudeMessageRow>,
        provider_account_id: &ProviderAccountId,
    ) -> (Vec<ClaudeStreamedPiece>, Vec<ClaudeMessageRow>) {
        let Some(message_id) = frame.provider_message_id() else {
            return (Vec::new(), rows);
        };
        let key = match self.responses.take_frame(message_id, frame.block_count()) {
            ClaudeFrameBlocks::Started(key) => key,
            // A frame that finishes no started block belongs to the response streaming now, or to
            // the next one once a `message_stop` closed its id, after the blocks earlier frames of
            // that response carried.
            ClaudeFrameBlocks::Unstarted { offset, attempt } => {
                let rows = rows
                    .into_iter()
                    .map(|row| stamp_block(row, offset, attempt))
                    .collect();
                return (Vec::new(), rows);
            }
        };
        let (message_id, block_index) = (key.message_id.clone(), key.block_index);
        let mut pieces = Vec::new();
        let mut unstreamed = Vec::new();
        for row in rows {
            let Some((mut prose, final_text)) = ProseRow::of(&row) else {
                unstreamed.push(row);
                continue;
            };
            if let Some(unfinished) = self.unfinished_blocks_by_message.get_mut(&message_id) {
                unfinished.remove(&block_index);
            }
            if let Some(uuid) = frame.uuid() {
                self.block_key_by_message_uuid
                    .insert(uuid.to_owned(), key.clone());
            }
            self.prose_rows.remove(&key);
            // The frame names its block by its index in the frame, so the last piece takes the
            // streamed block's, as the pieces before it did, and joins their row.
            prose.payload.provider_block = key.provider_block();
            let last_piece = match self.text.complete(&key, final_text) {
                StreamedTextCompletion::Completed { last_piece } => last_piece,
                StreamedTextCompletion::Diverged { last_piece } => {
                    report(
                        provider_account_id,
                        DriverDiagnosticKind::StreamedTextDiverged,
                        "assistant",
                        "the assistant frame's text does not begin with what streamed of its \
                         block, so the streamed pieces stand and the frame's text is not written \
                         again",
                        Map::from_iter([
                            ("messageId".to_owned(), Value::from(message_id.clone())),
                            ("blockIndex".to_owned(), Value::from(block_index)),
                        ]),
                    );
                    last_piece
                }
            };
            pieces.extend(last_piece.map(|piece| ClaudeStreamedPiece {
                block_key: key.clone(),
                row: prose.with_body(piece),
            }));
        }
        (pieces, unstreamed)
    }

    /// The key of the block the open turn's assistant frame `message_uuid` finished, if it
    /// streamed.
    pub(crate) fn block_key_for(&self, message_uuid: &str) -> Option<&ClaudeStreamedBlockKey> {
        self.block_key_by_message_uuid.get(message_uuid)
    }

    /// Forgets the open turn's assistant frames, as the next turn opens.
    pub(crate) fn open_turn(&mut self) {
        self.block_key_by_message_uuid.clear();
    }

    /// Answers what still waits of the blocks `run_id`'s turn left unfinished, as the turn ends.
    pub(crate) fn end_turn(&mut self, run_id: RunId) -> Vec<ClaudeStreamedPiece> {
        let pieces = self.text.end_turn(&run_id.to_string(), |_| true);
        self.responses.clear();
        self.unfinished_blocks_by_message.clear();
        let rows = self.rows_of(pieces);
        self.prose_rows
            .retain(|_, row| row.payload.run_id != run_id);
        rows
    }

    /// Answers what still waits of every block, as the session's process is gone.
    pub(crate) fn end_all(&mut self) -> Vec<ClaudeStreamedPiece> {
        let pieces = self.text.end_all();
        let rows = self.rows_of(pieces);
        self.responses.clear();
        self.prose_rows.clear();
        rows
    }

    // The rows of streamed pieces.
    fn rows_of(
        &self,
        pieces: Vec<StreamedTextPiece<ClaudeStreamedBlockKey>>,
    ) -> Vec<ClaudeStreamedPiece> {
        pieces
            .into_iter()
            .filter_map(|piece| {
                let row = self.prose_rows.get(&piece.key)?.with_body(piece.text);
                Some(ClaudeStreamedPiece {
                    block_key: piece.key,
                    row,
                })
            })
            .collect()
    }

    fn drop_abandoned(
        &mut self,
        session_id: SessionId,
        provider_account_id: &ProviderAccountId,
        message_id: &str,
        from: Option<u64>,
    ) {
        let (Some(from), Some(unfinished)) =
            (from, self.unfinished_blocks_by_message.get_mut(message_id))
        else {
            return;
        };
        let abandoned = unfinished.split_off(&from);
        if abandoned.is_empty() {
            return;
        }
        // The cut-short response is the one under the id this `message_stop` closes.
        let attempt = self.responses.attempt_of(message_id);
        let stored_block_count = abandoned
            .into_iter()
            .filter(|block_index| {
                let key = ClaudeStreamedBlockKey {
                    message_id: message_id.to_owned(),
                    attempt,
                    block_index: *block_index,
                };
                self.prose_rows.remove(&key);
                self.text.discard(&key)
            })
            .count();
        report(
            provider_account_id,
            DriverDiagnosticKind::StreamedBlocksAbandoned,
            "stream_event",
            "Claude Code stopped reading a response and will never finish these blocks, so what \
             still waited of them is dropped; pieces already stored stay",
            Map::from_iter([
                ("sessionId".to_owned(), Value::from(session_id.to_string())),
                ("messageId".to_owned(), Value::from(message_id)),
                ("fromBlockIndex".to_owned(), Value::from(from)),
                (
                    "storedBlockCount".to_owned(),
                    Value::from(stored_block_count),
                ),
            ]),
        );
    }
}

impl ProseRow {
    fn with_body(&self, body: String) -> ClaudeMessageRow {
        let row = match self.kind {
            ProseKind::Thinking => ClaudeRow::Thinking(self.payload.clone()),
            ProseKind::Text => {
                ClaudeRow::Late(LateAppendableRow::AgentMessageSent(self.payload.clone()))
            }
        };
        ClaudeMessageRow::unpaired(row, body)
    }

    // The prose row an assistant frame's row is, or `None` for a tool call or a result.
    fn of(row: &ClaudeMessageRow) -> Option<(Self, &str)> {
        let ClaudeMessageBody::Text(text) = &row.body else {
            return None;
        };
        let (kind, payload) = match &row.row {
            ClaudeRow::Thinking(payload) => (ProseKind::Thinking, payload),
            ClaudeRow::Late(LateAppendableRow::AgentMessageSent(payload)) => {
                (ProseKind::Text, payload)
            }
            ClaudeRow::Late(_) | ClaudeRow::AfterRun(_) => return None,
        };
        Some((
            Self {
                kind,
                payload: payload.clone(),
            },
            text.as_str(),
        ))
    }
}

impl ClaudeStreamedBlockKey {
    /// The block a piece of this block names.
    pub(crate) fn provider_block(&self) -> Option<ProviderBlock> {
        ProviderBlock::new(self.block_index, self.attempt)
    }
}

fn report(
    provider_account_id: &ProviderAccountId,
    kind: DriverDiagnosticKind,
    raw_wire_type: &str,
    disposition_reason: &str,
    details: Map<String, Value>,
) {
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: Some(provider_account_id.clone()),
        kind,
        raw_wire_type: Some(raw_wire_type.to_owned()),
        disposition_reason: disposition_reason.to_owned(),
        details,
    });
}

// A stream_event normally carries its own id. Some streams identify the response only
// in message_start. End that association on stop, an unidentified start or a conflicting
// response. Never attach a forwarded helper delta to the lead.
fn read_stream_event(
    frame: StreamEventFrame,
    open: &mut Option<String>,
) -> Option<ClaudeStreamEvent> {
    if frame.parent_tool_use_id.is_some() {
        return None;
    }
    let event = frame.event?;
    let kind = event.event_type.as_deref()?;
    let envelope = frame.api_message_id.filter(|id| !id.is_empty());
    if kind == "message_start" {
        *open = envelope.or_else(|| event.message?.id.filter(|id| !id.is_empty()));
        return Some(ClaudeStreamEvent::MessageStarted {
            message_id: open.clone(),
        });
    }
    let message_id = envelope.or_else(|| open.clone())?;
    if kind == "message_stop" || open.as_ref().is_some_and(|id| id != &message_id) {
        *open = None;
    }
    let block_index = event.index.as_ref().and_then(read_block_index);
    match kind {
        "message_delta" => Some(ClaudeStreamEvent::OutputTokens {
            message_id,
            count: event.usage?.output_tokens?,
        }),
        "content_block_start" => Some(ClaudeStreamEvent::BlockStarted {
            message_id,
            block_index: block_index?,
        }),
        "content_block_delta" => {
            let delta = event.delta?;
            let (kind, piece) = match delta.delta_type.as_deref()? {
                "text_delta" => (ProseKind::Text, delta.text?),
                "thinking_delta" => (ProseKind::Thinking, delta.thinking?),
                _ => return None,
            };
            Some(ClaudeStreamEvent::ProsePiece {
                message_id,
                block_index: block_index?,
                kind,
                piece,
            })
        }
        "message_stop" => Some(ClaudeStreamEvent::MessageStopped {
            message_id,
            abandoned_from_index: frame
                .abandoned_blocks
                .and_then(|abandoned| abandoned.from_block_index)
                .as_ref()
                .and_then(read_block_index),
        }),
        _ => None,
    }
}

// A whole, non-negative block index; a fraction or a negative number is none.
fn read_block_index(value: &Value) -> Option<u64> {
    value.as_u64()
}

// A prose row with its block moved past `offset` earlier blocks and named under response
// `attempt`; any other row as it is.
fn stamp_block(mut row: ClaudeMessageRow, offset: u64, attempt: u64) -> ClaudeMessageRow {
    if let ClaudeRow::Thinking(payload)
    | ClaudeRow::Late(LateAppendableRow::AgentMessageSent(payload)) = &mut row.row
    {
        payload.provider_block = payload
            .provider_block
            .and_then(|block| ProviderBlock::new(offset + block.index.get(), attempt));
    }
    row
}
