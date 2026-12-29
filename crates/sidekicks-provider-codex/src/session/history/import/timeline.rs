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

use super::children::Children;
use super::{RecordedItems, RecordedTurn, internal, map_item};
use crate::app_server_protocol::{
    THREAD_REALTIME_LIST_METHOD, THREAD_TIMELINE_LIST_METHOD, ThreadRealtimeListParams,
    ThreadRealtimeOrder, ThreadTimelineListParams, USER_MESSAGE_ITEM_TYPE,
};
use crate::delivery::rows::{CodexRowRun, item_type};
use crate::realtime::delegation;
use crate::session::errors::{CODEX_INVALID_REQUEST_CODE, CodexError};
use crate::session::history::record::activity::Activity;
use crate::session::history::{CODEX_TURNS_PAGE_LIMIT, PageCursor, read_page};
use crate::transport::connection::{
    CodexAppServerConnection, CodexPageCursors, unreadable_json_reply, unreadable_reply,
};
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
        source_event_ids: Vec<String>,
    },
    SessionInputSaved {
        reason: String,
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
                .map_err(|error| unreadable_json_reply(THREAD_TIMELINE_LIST_METHOD, error))?;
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
        persisted(connection, thread, Projection::Receipts)
            .await?
            .receipts
    } else {
        Receipts::default()
    };
    entries.reverse();
    map_entries(connection, request, shells, &entries, receipts)
        .await
        .map(Some)
}

// Accepted model input has a different id from the displayed user item.
// Match the exact turn and complete raw text, consuming each receipt once.
#[derive(Default)]
struct Receipts {
    accepted: HashMap<(String, String), VecDeque<Vec<String>>>,
    // Newer calls save context directly, without generating a tail user item.
    saved_ends: HashSet<String>,
}

enum Projection<'a> {
    Receipts,
    Archive,
    Terminal {
        turn: &'a str,
        first: Option<i64>,
        last: Option<i64>,
    },
}

#[derive(Default)]
struct Persisted {
    receipts: Receipts,
    speech: VecDeque<Voice>,
}

async fn persisted(
    connection: &CodexAppServerConnection,
    thread: &str,
    projection: Projection<'_>,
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
    let mut include_speech = !matches!(projection, Projection::Receipts);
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
            .map_err(|error| unreadable_json_reply(THREAD_REALTIME_LIST_METHOD, error))?;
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
            if let Content::TurnInputAccepted {
                turn_id,
                input,
                source_event_ids,
            } = item.content
            {
                if matches!(projection, Projection::Terminal { turn, .. } if turn != turn_id) {
                    continue;
                }
                history
                    .receipts
                    .accepted
                    .entry((turn_id, input))
                    .or_default()
                    .push_back(source_event_ids);
            } else if let Content::SessionInputSaved { reason } = item.content {
                if reason == "sessionEnd" {
                    history.receipts.saved_ends.insert(item.realtime_session_id);
                }
            } else {
                if let Projection::Terminal { first, last, .. } = projection
                    && let Some(observed) = item.observed_at_ms
                {
                    // Retain only calls which can overlap this terminal turn.
                    if matches!(item.content, Content::RealtimeSessionClosed)
                        && first.is_some_and(|time| observed < time)
                    {
                        history.speech.clear();
                        continue;
                    }
                    if matches!(item.content, Content::RealtimeSessionStarted) {
                        include_speech = last.is_none_or(|time| observed <= time);
                    }
                }
                if include_speech {
                    history.speech.push_back(item);
                }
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
    let mut history = persisted(
        connection,
        &request.provider_session_id,
        Projection::Archive,
    )
    .await?;
    let mut entries = Vec::new();
    for turn in turns {
        let turn_id = turn.recorded.id;
        let mut drain = |at: Option<i64>, entries: &mut Vec<Entry>| {
            while history.speech.front().is_some_and(|item| item.precedes(at)) {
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
            drain(item_time(&item), &mut entries);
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
    map_entries(connection, request, shells, &entries, history.receipts).await
}

fn item_time(item: &Map<String, Value>) -> Option<i64> {
    item.get("startedAtMs")
        .and_then(Value::as_i64)
        .or_else(|| item.get("completedAtMs").and_then(Value::as_i64))
}

impl Voice {
    // At equal millisecond precision Codex records the tail before closing.
    fn precedes(&self, at: Option<i64>) -> bool {
        self.observed_at_ms
            .zip(at)
            .is_some_and(|(voice, ordinary)| {
                voice < ordinary
                    || (voice == ordinary
                        && !matches!(self.content, Content::RealtimeSessionClosed))
            })
    }

    fn words(&self) -> Option<(&Role, &str)> {
        match &self.content {
            Content::TranscriptSegment { role, text }
            | Content::Frame {
                channels:
                    Channels {
                        voice_transcript: Transcript { role, text },
                    },
            } => Some((role, text)),
            Content::RealtimeSessionStarted
            | Content::RealtimeSessionClosed
            | Content::TurnInputAccepted { .. }
            | Content::SessionInputSaved { .. }
            | Content::Other => None,
        }
    }

    fn row(&self) -> Result<Option<ImportedRow>, CodexError> {
        let Some((role, text)) = self.words() else {
            return Ok(None);
        };
        let answer_id = matches!(role, Role::Assistant).then(|| self.id.clone());
        let at = self
            .observed_at_ms
            .and_then(|time| jiff::Timestamp::from_millisecond(time).ok())
            .and_then(WireInstant::from_timestamp);
        Ok(SpokenMessage::new(text.to_owned(), answer_id)
            .map_err(internal)?
            .map(|spoken| ImportedRow::Spoken(spoken, at)))
    }
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// Compare whole recorded speaker lines. V1 keeps the final UTF-8 suffix
// of the escaped field. It may even cut through an XML entity.
fn matching_suffix<'a>(segments: &[&'a Voice], delta: &str) -> Option<Vec<&'a Voice>> {
    const FIELD_BYTES: usize = 4 * 1024;
    const MARKER: &str = "…";
    let capped = delta
        .strip_prefix(MARKER)
        .filter(|_| delta.len() <= FIELD_BYTES);
    let mut remaining = Some(delta);
    let mut tail = Vec::new();
    let mut bytes = 0;
    for (index, segment) in segments.iter().enumerate().rev() {
        let (role, text) = segment.words()?;
        let prefix = match role {
            Role::Assistant => "assistant: ",
            Role::User => "user: ",
        };
        let line = format!("{prefix}{}", escaped(text));
        remaining = remaining.and_then(|rest| rest.strip_suffix(line.as_str()));
        if remaining == Some("") {
            return Some(segments[index..].to_vec());
        }
        remaining = remaining.and_then(|rest| rest.strip_suffix('\n'));
        if let Some(expected) = capped {
            bytes += line.len() + usize::from(!tail.is_empty());
            tail.push(line);
            if bytes > FIELD_BYTES {
                tail.reverse();
                let field = tail.join("\n");
                let start = field.ceil_char_boundary(bytes - (FIELD_BYTES - MARKER.len()));
                let first = index + usize::from(start >= tail[0].len());
                return (&field[start..] == expected).then(|| segments[first..].to_vec());
            }
        } else if remaining.is_none() {
            return None;
        }
    }
    None
}

// V1 can write its final user item before sealing the final frame. Defer the
// decision to the same call's closing marker, including across page boundaries.
#[derive(Default)]
struct Origins<'a> {
    session: Option<&'a str>,
    legacy: bool,
    pending: Option<(usize, String)>,
    segments: Vec<&'a Voice>,
    seen: HashSet<(&'a str, &'a str)>,
    receipts: Receipts,
    matched: HashMap<usize, Vec<&'a Voice>>,
}

impl<'a> Origins<'a> {
    fn observe(&mut self, voice: &'a Voice) -> Result<(), CodexError> {
        let session = voice.realtime_session_id.as_str();
        if session.is_empty() || voice.id.is_empty() {
            return Err(unreadable_reply(THREAD_TIMELINE_LIST_METHOD));
        }
        if !self.seen.insert((session, &voice.id)) {
            return Ok(());
        }
        if matches!(voice.content, Content::RealtimeSessionStarted) {
            self.session = Some(session);
            self.legacy = voice.observed_at_ms.is_none();
            self.pending = None;
            self.segments.clear();
        } else if self.session == Some(session) {
            if matches!(voice.content, Content::RealtimeSessionClosed) {
                if let Some((index, delta)) = self.pending.take()
                    && !self.receipts.saved_ends.contains(session)
                    && let Some(rows) = matching_suffix(&self.segments, &delta)
                {
                    self.matched.insert(index, rows);
                }
                self.session = None;
                self.segments.clear();
            } else if voice.words().is_some() {
                self.segments.push(voice);
            }
        }
        Ok(())
    }

    fn user(&mut self, index: usize, turn: &str, item: &Map<String, Value>) {
        self.pending = None;
        if let Some(handoff) = delegation(item) {
            if let Some(ids) = self
                .receipts
                .accepted
                .get_mut(&(turn.to_owned(), handoff.envelope.to_owned()))
                .and_then(VecDeque::pop_front)
            {
                let ids: HashSet<_> = ids.into_iter().collect();
                self.matched.insert(
                    index,
                    self.segments
                        .iter()
                        .copied()
                        .filter(|voice| ids.contains(&voice.id))
                        .collect(),
                );
            } else if self.session.is_some()
                && handoff.tail
                && item.get("startedAtMs").and_then(Value::as_i64)
                    == item.get("completedAtMs").and_then(Value::as_i64)
            {
                // An ordinary user prompt ends any previous pending flush.
                self.pending = handoff.transcript.map(|delta| (index, delta.to_owned()));
                return;
            } else if self.session.is_some() && self.legacy && !handoff.tail {
                let input = handoff.input.as_str();
                let last_user = self
                    .segments
                    .iter()
                    .rev()
                    .copied()
                    .find(|voice| matches!(voice.words(), Some((Role::User, _))));
                let spoken = last_user.filter(|voice| {
                    voice
                        .words()
                        .is_some_and(|(_, text)| text.trim() == input.trim())
                });
                let rows = match handoff.transcript {
                    Some(delta) if spoken.is_some() || escaped(input) == delta => {
                        matching_suffix(&self.segments, delta)
                    }
                    None => spoken.map(|voice| vec![voice]),
                    Some(_) => None,
                };
                if let Some(rows) = rows {
                    self.matched.insert(index, rows);
                }
            }
        }
        self.segments.clear();
    }
}

/// Resolve only possible handoffs on the selected native turn. Keep the original
/// cursor and the ordinary item mapper, with no speech read on ordinary turns.
pub(super) async fn terminal(
    connection: &CodexAppServerConnection,
    thread: &str,
    selected: &RecordedItems,
) -> Result<HashMap<usize, Vec<ImportedRow>>, CodexError> {
    if !selected
        .items
        .iter()
        .any(|item| item_type(item) == Some(USER_MESSAGE_ITEM_TYPE) && delegation(item).is_some())
    {
        return Ok(HashMap::new());
    }
    let times = selected.items.iter().filter_map(item_time);
    let history = persisted(
        connection,
        thread,
        Projection::Terminal {
            turn: &selected.id,
            first: times.clone().min(),
            last: times.max(),
        },
    )
    .await?;
    let mut speech = history.speech.iter().peekable();
    let mut origins = Origins {
        receipts: history.receipts,
        ..Origins::default()
    };
    for (index, item) in selected.items.iter().enumerate() {
        if item_type(item) != Some(USER_MESSAGE_ITEM_TYPE) {
            continue;
        }
        let at = item_time(item);
        while let Some(voice) = speech.next_if(|voice| voice.precedes(at)) {
            origins.observe(voice)?;
        }
        origins.user(index, &selected.id, item);
    }
    for voice in speech {
        if origins.pending.is_none() {
            break;
        }
        origins.observe(voice)?;
    }
    origins
        .matched
        .into_iter()
        .map(|(index, segments)| {
            let rows = segments
                .into_iter()
                .filter_map(|voice| voice.row().transpose())
                .collect::<Result<Vec<_>, _>>()?;
            Ok((index, rows))
        })
        .collect()
}

async fn map_entries(
    connection: &CodexAppServerConnection,
    request: &ConversationRead,
    shells: &Arc<[PathBuf]>,
    entries: &[Entry],
    receipts: Receipts,
) -> Result<Vec<ImportedTurn>, CodexError> {
    let binding_id = mint_runtime_binding_id();
    let mut turns = Vec::<ImportedTurn>::new();
    let mut children = Children::default();
    let mut open = None;
    let mut origins = Origins {
        receipts,
        ..Origins::default()
    };
    for (index, entry) in entries.iter().enumerate() {
        match entry {
            Entry::Realtime { item } => origins.observe(item)?,
            Entry::Item { turn_id, item } if item_type(item) == Some(USER_MESSAGE_ITEM_TYPE) => {
                origins.user(index, turn_id, item);
            }
            Entry::Item { item, .. } => children.note(&request.provider_session_id, item),
            Entry::TurnStarted { .. } | Entry::TurnCompleted { .. } => {}
        }
    }
    let mut activity = Activity::new(connection, &request.provider_session_id, None);
    activity.descendants(&mut children, None);
    for (index, entry) in entries.iter().enumerate() {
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
                activity.begin_turn(turn_id);
            }
            Entry::Realtime { item } => {
                if origins
                    .seen
                    .remove(&(item.realtime_session_id.as_str(), item.id.as_str()))
                    && let Some(row) = item.row()?
                {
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
                if open != Some(turn_id) {
                    return Err(unreadable_reply(THREAD_TIMELINE_LIST_METHOD));
                }
                if origins.matched.contains_key(&index) {
                    continue;
                }
                let turn = turns.last_mut().expect("an open turn has a group");
                let run = CodexRowRun {
                    session_id: request.session_id,
                    agent_id: request.agent_id,
                    run_id: turn.run_id,
                    binding_id: binding_id.clone(),
                };
                map_item(turn, item, &run, shells, &mut activity).await?;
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
                turn.end = recorded_codex_turn_end(turn.run_id, status, error.as_ref());
            }
        }
    }
    children
        .append(connection, request, shells, &mut turns)
        .await?;
    Ok(turns)
}
