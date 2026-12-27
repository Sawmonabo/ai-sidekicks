//! Codex interleaves ordinary work and sealed speech on its rollout timeline.
//! A handoff can refer to the same words, but it is never a second transcript.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::import::{ConversationRead, ImportedRow, ImportedTurn};
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;
use sidekicks_provider::voice::call::SpokenMessage;

use super::{RecordedTurn, internal, map_item};
use crate::app_server_protocol::{
    THREAD_REALTIME_LIST_METHOD, THREAD_TIMELINE_LIST_METHOD, ThreadRealtimeListParams,
    ThreadRealtimeOrder, ThreadTimelineListParams, USER_MESSAGE_ITEM_TYPE,
};
use crate::delivery::rows::{CodexRowRun, item_type};
use crate::realtime::delegation;
use crate::session::errors::{CODEX_INVALID_REQUEST_CODE, CodexError};
use crate::session::history::{CODEX_TURNS_PAGE_LIMIT, PageCursor, read_page};
use crate::transport::connection::{CodexAppServerConnection, CodexPageCursors, unreadable_reply};
use crate::turn_evidence::recorded_codex_turn_end;

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum Entry {
    TurnStarted {
        turn_id: String,
        started_at: Option<i64>,
    },
    Item {
        turn_id: String,
        item: Map<String, Value>,
    },
    Realtime {
        item: Voice,
    },
    TurnCompleted {
        turn_id: String,
        status: String,
        error: Option<Value>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Voice {
    id: String,
    realtime_session_id: String,
    observed_at_ms: Option<i64>,
    #[serde(flatten)]
    content: Content,
}

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum Content {
    RealtimeSessionStarted,
    RealtimeSessionClosed,
    TranscriptSegment {
        role: Role,
        text: String,
    },
    Frame {
        channels: Channels,
    },
    TurnInputAccepted {
        turn_id: String,
        input: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Channels {
    voice_transcript: Transcript,
}

#[derive(Deserialize)]
struct Transcript {
    role: Role,
    text: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum Role {
    User,
    Assistant,
}

fn separate_reads(error: &CodexError, thread: &str) -> bool {
    error.unsupported_method() == Some(THREAD_TIMELINE_LIST_METHOD)
        || matches!(error, CodexError::ProviderRequest {
            code: CODEX_INVALID_REQUEST_CODE, message, ..
        } if message == &format!("thread {thread} is archived"))
}

/// Each page is oldest first but its cursor leads to the preceding page.
/// Keep equal positions together in the service's own boundary order.
pub(super) async fn read(
    connection: &CodexAppServerConnection,
    request: &ConversationRead,
    shells: &Arc<[PathBuf]>,
) -> Result<Option<Vec<ImportedTurn>>, CodexError> {
    #[derive(Deserialize)]
    struct Positioned {
        position: u64,
        #[serde(flatten)]
        entry: Entry,
    }
    let thread = &request.provider_session_id;
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    let mut entries = Vec::new();
    let mut newest = None;
    let mut needs_receipts = false;
    loop {
        let params = ThreadTimelineListParams {
            thread_id: thread.clone(),
            limit: Some(CODEX_TURNS_PAGE_LIMIT),
            cursor,
        };
        let reply = match connection
            .request(THREAD_TIMELINE_LIST_METHOD, &params)
            .await
        {
            Ok(reply) => reply,
            Err(error) if entries.is_empty() && separate_reads(&error, thread) => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let page = read_page(THREAD_TIMELINE_LIST_METHOD, &reply, "timeline entries")?;
        if !page.has_cursor
            || page.next_cursor.as_deref() == Some("")
            || page.data.is_empty() && (!entries.is_empty() || page.next_cursor.is_some())
        {
            return Err(unreadable_reply(THREAD_TIMELINE_LIST_METHOD));
        }
        for raw in page.data.into_iter().rev() {
            let Positioned { position, entry } = serde_json::from_str(raw.get())
                .map_err(|_| unreadable_reply(THREAD_TIMELINE_LIST_METHOD))?;
            if newest.is_some_and(|prior| position > prior) {
                return Err(unreadable_reply(THREAD_TIMELINE_LIST_METHOD));
            }
            newest = Some(position);
            needs_receipts |= matches!(&entry, Entry::Item { item, .. }
                if item_type(item) == Some(USER_MESSAGE_ITEM_TYPE) && delegation(item).is_some());
            entries.push(entry);
        }
        cursor = cursors.next(THREAD_TIMELINE_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            break;
        }
    }
    // The mixed timeline deliberately omits handoff receipts. The independent
    // read includes them, but its speech is already present on the timeline.
    let receipts = if needs_receipts {
        persisted(connection, thread, false).await?.receipts
    } else {
        Receipts::default()
    };
    map_entries(request, shells, entries.into_iter().rev(), receipts).map(Some)
}

// Accepted model input has a different id from the displayed user item.
// Match the exact turn and complete raw text, consuming each receipt once.
type Receipts = HashMap<(String, String), usize>;

#[derive(Default)]
struct Persisted {
    receipts: Receipts,
    speech: VecDeque<Voice>,
}

async fn persisted(
    connection: &CodexAppServerConnection,
    thread: &str,
    include_speech: bool,
) -> Result<Persisted, CodexError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Page {
        data: Vec<Record>,
        snapshot_end: u64,
        next_cursor: PageCursor,
        coverage: String,
    }
    #[derive(Deserialize)]
    struct Record {
        item: Voice,
    }
    let mut history = Persisted::default();
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    let mut snapshot_end = None;
    loop {
        let params = ThreadRealtimeListParams {
            thread_id: thread.to_owned(),
            session_id: None,
            from_observed_at_ms: None,
            to_observed_at_ms: None,
            order: Some(ThreadRealtimeOrder::Position),
            after_position: None,
            event_id: None,
            cursor,
            limit: Some(CODEX_TURNS_PAGE_LIMIT),
            snapshot_end,
            required_through_position: None,
        };
        let reply = match connection
            .request(THREAD_REALTIME_LIST_METHOD, &params)
            .await
        {
            Ok(reply) => reply,
            Err(error)
                if snapshot_end.is_none()
                    && error.unsupported_method() == Some(THREAD_REALTIME_LIST_METHOD) =>
            {
                return Ok(history);
            }
            Err(error) => return Err(error),
        };
        let page: Page = serde_json::from_str(reply.get())
            .map_err(|_| unreadable_reply(THREAD_REALTIME_LIST_METHOD))?;
        if snapshot_end.is_none() && page.coverage == "unsupported" {
            return Ok(history);
        }
        let PageCursor::Present(next_cursor) = page.next_cursor else {
            return Err(unreadable_reply(THREAD_REALTIME_LIST_METHOD));
        };
        if page.coverage != "ready"
            || snapshot_end.is_some_and(|end| end != page.snapshot_end)
            || next_cursor.as_deref() == Some("")
            || (page.data.is_empty() && (snapshot_end.is_some() || next_cursor.is_some()))
        {
            return Err(unreadable_reply(THREAD_REALTIME_LIST_METHOD));
        }
        snapshot_end = Some(page.snapshot_end);
        for Record { item } in page.data {
            if let Content::TurnInputAccepted { turn_id, input } = item.content {
                *history.receipts.entry((turn_id, input)).or_default() += 1;
            } else if include_speech {
                history.speech.push_back(item);
            }
        }
        cursor = cursors.next(THREAD_REALTIME_LIST_METHOD, next_cursor)?;
        if cursor.is_none() {
            return Ok(history);
        }
    }
}

/// Archived threads do not expose the mixed timeline. Keep native order in each
/// stream and merge at the recorded item times without reordering tool pairs.
pub(super) async fn from_turns(
    connection: &CodexAppServerConnection,
    request: &ConversationRead,
    turns: Vec<RecordedTurn>,
    shells: &Arc<[PathBuf]>,
) -> Result<Vec<ImportedTurn>, CodexError> {
    let mut history = persisted(connection, &request.provider_session_id, true).await?;
    let mut entries = Vec::new();
    for turn in turns {
        let turn_id = turn.recorded.id;
        let mut drain = |at: Option<i64>, entries: &mut Vec<Entry>| {
            while history.speech.front().is_some_and(|item| {
                item.observed_at_ms
                    .zip(at)
                    .is_some_and(|(voice, ordinary)| voice <= ordinary)
            }) {
                if let Some(item) = history.speech.pop_front() {
                    entries.push(Entry::Realtime { item });
                }
            }
        };
        drain(
            turn.started_at.and_then(|time| time.checked_mul(1000)),
            &mut entries,
        );
        entries.push(Entry::TurnStarted {
            turn_id: turn_id.clone(),
            started_at: turn.started_at,
        });
        for item in turn.recorded.items {
            drain(
                item.get("startedAtMs")
                    .and_then(Value::as_i64)
                    .or_else(|| item.get("completedAtMs").and_then(Value::as_i64)),
                &mut entries,
            );
            entries.push(Entry::Item {
                turn_id: turn_id.clone(),
                item,
            });
        }
        entries.push(Entry::TurnCompleted {
            turn_id,
            status: turn.status,
            error: turn.error,
        });
    }
    entries.extend(
        history
            .speech
            .into_iter()
            .map(|item| Entry::Realtime { item }),
    );
    map_entries(request, shells, entries, history.receipts)
}

// Earlier calls expose transcript segments without acceptance receipts. Match
// their unconsumed speech, never the wrapper syntax alone. A later identical
// message is a separate prompt unless Codex provides new evidence for it.
#[derive(Default)]
struct Speech {
    seen: HashSet<(String, String)>,
    session: String,
    closed: bool,
    transcript: String,
    last_user: Option<String>,
    receipts: Receipts,
}

impl Speech {
    fn consume(&mut self, turn: &str, item: &Map<String, Value>) -> bool {
        // A typed prompt supersedes the preceding speech as well. Receipt
        // matching remains exact even when delivery lagged behind a steer.
        let last_user = self.last_user.take();
        let transcript = std::mem::take(&mut self.transcript);
        let Some(handoff) = delegation(item) else {
            return false;
        };
        let receipt = self
            .receipts
            .get_mut(&(turn.to_owned(), handoff.envelope.to_owned()));
        let recorded = receipt.is_some_and(|remaining| {
            if *remaining == 0 {
                return false;
            }
            *remaining -= 1;
            true
        });
        let same_input = !self.closed
            && !handoff.tail
            && last_user
                .as_deref()
                .is_some_and(|text| text.trim() == handoff.input.trim());
        let same_transcript = handoff.transcript.as_deref().is_some_and(|delta| {
            !delta.is_empty()
                && (transcript == delta
                    || transcript
                        .strip_suffix(delta)
                        .is_some_and(|prefix| prefix.ends_with('\n')))
        });
        recorded
            || (same_input && handoff.transcript.is_none())
            || (same_transcript && (handoff.tail || !self.closed))
    }

    fn observe(&mut self, item: Voice) -> Result<Option<ImportedRow>, CodexError> {
        let Voice {
            id,
            realtime_session_id,
            observed_at_ms,
            content,
        } = item;
        if realtime_session_id.is_empty() || id.is_empty() {
            return Err(unreadable_reply(THREAD_TIMELINE_LIST_METHOD));
        }
        if !self.seen.insert((realtime_session_id.clone(), id.clone())) {
            return Ok(None);
        }
        if self.session != realtime_session_id {
            self.session = realtime_session_id;
            self.closed = false;
            self.transcript.clear();
            self.last_user = None;
        }
        let Transcript { role, text } = match content {
            Content::TranscriptSegment { role, text } => Transcript { role, text },
            Content::Frame { channels } => channels.voice_transcript,
            Content::RealtimeSessionClosed => {
                self.closed = true;
                return Ok(None);
            }
            Content::RealtimeSessionStarted
            | Content::Other
            | Content::TurnInputAccepted { .. } => return Ok(None),
        };
        let answer_id = match role {
            Role::User => None,
            Role::Assistant => Some(id),
        };
        let Some(spoken) = SpokenMessage::new(text, answer_id).map_err(internal)? else {
            return Ok(None);
        };
        if !self.transcript.is_empty() {
            self.transcript.push('\n');
        }
        if spoken.answer_id.is_some() {
            self.transcript.push_str("assistant: ");
        } else {
            self.transcript.push_str("user: ");
            self.last_user = Some(spoken.text.as_str().to_owned());
        }
        self.transcript.push_str(spoken.text.as_str());
        let at = observed_at_ms
            .and_then(|time| jiff::Timestamp::from_millisecond(time).ok())
            .and_then(WireInstant::from_timestamp);
        Ok(Some(ImportedRow::Spoken(spoken, at)))
    }
}

fn map_entries(
    request: &ConversationRead,
    shells: &Arc<[PathBuf]>,
    entries: impl IntoIterator<Item = Entry>,
    receipts: Receipts,
) -> Result<Vec<ImportedTurn>, CodexError> {
    let binding_id = mint_runtime_binding_id();
    let mut turns = Vec::<ImportedTurn>::new();
    let mut open = None;
    let mut speech = Speech {
        receipts,
        ..Speech::default()
    };
    for entry in entries {
        match entry {
            Entry::TurnStarted {
                turn_id,
                started_at,
            } => {
                let at = started_at
                    .and_then(|time| jiff::Timestamp::from_second(time).ok())
                    .and_then(WireInstant::from_timestamp);
                let mut turn = ImportedTurn::new(at);
                turn.end = recorded_codex_turn_end(turn.run_id, "inProgress", None);
                turns.push(turn);
                open = Some(turn_id);
            }
            Entry::Realtime { item } => {
                if let Some(row) = speech.observe(item)? {
                    if open.is_none() {
                        turns.push(ImportedTurn::new(None));
                    }
                    turns
                        .last_mut()
                        .expect("a speech row has a group")
                        .rows
                        .push(row);
                }
            }
            Entry::Item { turn_id, item } => {
                if open.as_ref() != Some(&turn_id) {
                    return Err(unreadable_reply(THREAD_TIMELINE_LIST_METHOD));
                }
                if item_type(&item) == Some(USER_MESSAGE_ITEM_TYPE)
                    && speech.consume(&turn_id, &item)
                {
                    continue;
                }
                let turn = turns.last_mut().expect("an open turn has a group");
                let run = CodexRowRun {
                    session_id: request.session_id,
                    agent_id: request.agent_id,
                    run_id: turn.run_id,
                    binding_id: binding_id.clone(),
                };
                map_item(turn, &item, &run, shells)?;
            }
            Entry::TurnCompleted {
                turn_id,
                status,
                error,
            } => {
                if open.take() != Some(turn_id) {
                    return Err(unreadable_reply(THREAD_TIMELINE_LIST_METHOD));
                }
                let turn = turns.last_mut().expect("an open turn has a group");
                turn.end = recorded_codex_turn_end(turn.run_id, &status, error.as_ref());
            }
        }
    }
    Ok(turns)
}
