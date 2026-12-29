//! Codex's rollout file read for price while its service's export is absent: each completed
//! response's `token_usage_record` of the file's own thread, with its `response_id`, which the
//! usage record passes over where it was read before. Its own model takes precedence over the
//! turn context. The tier comes from the file's own latest settings snapshot before it, a spawned
//! helper's at its root thread's tier; running totals and `token_count` lines are never read.
//! Each `web_search_call` response item with a `search` action after the file's own first
//! settings snapshot is read as one billed search, by its own id, at the model and tier of the
//! turn its line names, as a record is; opening a page or finding in one is no billed call. A
//! fork's or a helper's file opens with its parent's history copied, then its own snapshot, so a
//! copied search, like a copied record, which keeps its parent's thread, is never charged again.
//! A turn that settled with no record names the file as one that cannot be read until the file
//! yields a record, and the turn the file shows live is kept with its start. Only the payloads of
//! the kinds read are parsed, a response item only once it begins as a search, and only a usage
//! record that does not read is counted as refused. The private command runner also
//! reads the opening metadata alone to resolve a helper's role.

use std::collections::VecDeque;
use std::io::{self, BufRead as _, BufReader, Read as _};
use std::path::Path;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_provider::bounded_queue::remember;
use sidekicks_provider::pricing::receiver::records::RecordRefusal;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;

use super::fallback::open_thread_rollout;
use crate::DESCRIPTOR;
use crate::session::helper_roles::DEFAULT_ROLE;
use crate::telemetry::sighting::RecordUsage;

/// The record kind a completed response's usage is written under.
const TOKEN_USAGE_RECORD_KIND: &str = "token_usage_record";

/// The line kind a response item is written under.
const RESPONSE_ITEM_KIND: &str = "response_item";

/// The response item a hosted web search step is written as.
const WEB_SEARCH_CALL_TYPE: &str = "web_search_call";

/// How a web search step's payload begins: Codex writes a response item compact, its `type` tag
/// first, so any other item is passed over without a parse.
const WEB_SEARCH_CALL_START: &str = r#"{"type":"web_search_call""#;

/// The action of the one search step the API bills.
const BILLED_SEARCH_ACTION: &str = "search";

/// What a refused rollout record was read from, completing "a record in".
const ROLLOUT_FILE: &str = "a Codex rollout file";

/// How many turns' models, and how many turns that wrote a record, one file remembers; the file's
/// records name its newest turns, so the oldest is forgotten past it.
const TURNS_KEPT: usize = 64;

/// The thread a rollout file belongs to, as its first `session_meta` names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexRolloutThread {
    /// The file's own thread.
    pub(crate) thread_id: String,
    /// The thread it was spawned or forked from, which the walk to a session thread starts at.
    pub(crate) parent_thread_id: Option<String>,
    /// Whether a spawned helper wrote it, whose requests run at its root thread's tier.
    pub(crate) is_spawned_helper: bool,
}

/// The tier a rollout's request was sent at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexRolloutTier {
    /// The file's own last settings snapshot before the record; `None` where it names none, the
    /// standard rates.
    Snapshot(Option<String>),
    /// The root thread's tier live at the record, which the session's stored rows hold.
    RootThread,
}

/// One charge a rollout file states, to be priced as one request: a completed response's usage or
/// a billed hosted web search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexRolloutRequest {
    /// The file's own turn, including when the export arrives after that turn closed.
    pub(crate) turn_id: String,
    /// What is charged.
    pub(crate) charge: CodexRolloutCharge,
    /// The model on this request, or the turn's model where needed for pricing.
    pub(crate) model: String,
    /// Whether the completed response itself supplied the model.
    pub(crate) request_model: bool,
    /// The corresponding turn's configured effort, where given.
    pub(crate) effort: Option<ProviderToken>,
    /// The tier it was sent at.
    pub(crate) tier: CodexRolloutTier,
    /// When Codex wrote the line, in Unix milliseconds.
    pub(crate) at_ms: u64,
}

/// What a rollout line charges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexRolloutCharge {
    /// A completed response's own counts, input holding the cached and written share as Codex
    /// counts it, under Codex's id of the response, the request's key.
    Response {
        /// Codex's id of the response.
        response_id: String,
        /// Its own counts.
        counts: UsageAxisCounts,
    },
    /// A review forwarded by Codex to its parent's file, including incomplete usage.
    Guardian {
        /// Codex's response ID for this review.
        response_id: String,
        /// Usage attributed to the review itself.
        counts: UsageAxisCounts,
        /// Incomplete counts cannot establish a duplicate of a whole export.
        incomplete: bool,
    },
    /// One billed hosted web search, under the search item's own id.
    Search {
        /// The search item's id, the stream's item id too.
        search_id: String,
    },
}

/// What one rollout file's lines told so far: its thread, its turns' models, its own settings
/// snapshot's tier, the turns that wrote a record, whether a settled turn left no record since the
/// last one, and the turn live as its last line was read.
#[derive(Debug, Default)]
pub(crate) struct CodexRolloutFile {
    thread: Option<CodexRolloutThread>,
    turn_models: VecDeque<(String, String, Option<ProviderToken>)>,
    tier: Option<String>,
    is_own_settings_seen: bool,
    recorded_turns: VecDeque<String>,
    is_unreadable: bool,
    // The turn begun last and not ended, with its start's stamp where its line carries one.
    live_turn: Option<(String, Option<u64>)>,
}

// The members of a rollout line the reader reads: when it was written, its kind and what it
// holds, left unparsed until its kind is one the reader reads.
#[derive(Deserialize)]
struct RolloutLine {
    timestamp: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    payload: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct SessionMetaPayload {
    id: Option<String>,
    session_id: Option<String>,
    parent_thread_id: Option<String>,
    forked_from_id: Option<String>,
    thread_source: Option<String>,
    source: Option<Value>,
    agent_role: Option<String>,
    multi_agent_version: Option<String>,
}

impl SessionMetaPayload {
    fn spawn(&self) -> Option<&Value> {
        self.source.as_ref()?.get("subagent")?.get("thread_spawn")
    }
}

/// Return the role applied to this child. Only the opening record belongs to
/// the file for certain. A fork can include its parent's metadata after it.
pub(crate) fn read_helper_role(
    home: &Path,
    transcript: &Path,
    session: &str,
    thread: &str,
) -> io::Result<Option<String>> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let file = open_thread_rollout(home, transcript, thread)?;
    let mut line = Vec::new();
    BufReader::new(file.take(MAX_MESSAGE_BYTES as u64 + 1)).read_until(b'\n', &mut line)?;
    if !line.ends_with(b"\n") {
        return Err(invalid());
    }
    let line: RolloutLine = serde_json::from_slice(&line).map_err(|_invalid_line| invalid())?;
    if line.kind.as_deref() != Some("session_meta") {
        return Err(invalid());
    }
    let meta: SessionMetaPayload = line
        .payload
        .as_deref()
        .and_then(read_payload)
        .ok_or_else(invalid)?;
    if meta.id.as_deref() != Some(thread) || meta.session_id.as_deref() != Some(session) {
        return Err(invalid());
    }
    // A hosted worker can share a session without having a ThreadSpawn role.
    let Some(spawn) = meta.spawn() else {
        return Ok(None);
    };
    let parent = spawn
        .get("parent_thread_id")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if meta.thread_source.as_deref() != Some("subagent")
        || parent.is_empty()
        || parent == thread
        || meta.parent_thread_id.as_deref() != Some(parent)
    {
        return Err(invalid());
    }
    match (spawn.get("agent_role"), meta.agent_role.as_deref()) {
        (Some(Value::String(role)), Some(saved)) if role == saved => Ok(meta.agent_role),
        // V1 applies the default to an unnamed fresh child and records no role.
        // An unnamed full fork inherits its parent without applying that role.
        (Some(Value::Null), None) => {
            let implicit =
                meta.multi_agent_version.as_deref() == Some("v1") && meta.forked_from_id.is_none();
            Ok(implicit.then(|| DEFAULT_ROLE.to_owned()))
        }
        _ => Err(invalid()),
    }
}

#[derive(Deserialize)]
struct TurnContextPayload {
    effort: Option<Box<RawValue>>,
    turn_id: Option<String>,
    model: Option<String>,
}

// The members of a response item a search's charge reads.
#[derive(Deserialize)]
struct ResponseItemPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<String>,
    action: Option<SearchActionPayload>,
    internal_chat_message_metadata_passthrough: Option<ItemMetadataPayload>,
}

#[derive(Deserialize)]
struct SearchActionPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
}

// The turn Codex stamps on each response item at its history's write.
#[derive(Deserialize)]
struct ItemMetadataPayload {
    turn_id: Option<String>,
}

#[derive(Deserialize)]
struct UsageRecordPayload {
    model: Option<Box<RawValue>>,
    thread_id: Option<String>,
    turn_id: Option<String>,
    response_id: Option<String>,
    usage: Option<RecordUsage>,
}

#[derive(Deserialize)]
struct GuardianAttribution {
    parent_turn_id: String,
    model: String,
    #[serde(default)]
    incomplete_error: bool,
}

// The members of the events the reader reads: a settings snapshot, a turn's start and its end.
#[derive(Deserialize)]
struct EventPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
    thread_id: Option<String>,
    thread_settings: Option<SettingsSnapshot>,
    turn_id: Option<String>,
    error: Option<Value>,
    guardian: Option<GuardianAttribution>,
    response_id: Option<String>,
    token_usage: Option<RecordUsage>,
}

#[derive(Deserialize)]
struct SettingsSnapshot {
    service_tier: Option<String>,
}

impl CodexRolloutFile {
    /// The file's thread, once its first `session_meta` was read.
    pub(crate) fn thread(&self) -> Option<&CodexRolloutThread> {
        self.thread.as_ref()
    }

    /// Whether a turn that settled since the reading's start left no record since the file's last
    /// one.
    pub(crate) fn is_unreadable(&self) -> bool {
        self.is_unreadable
    }

    /// Whether a turn the file shows begun at or before `at_ms`, in Unix milliseconds, has not
    /// ended yet; one whose start carries no stamp counts as begun.
    pub(crate) fn has_turn_live_from(&self, at_ms: u64) -> bool {
        self.live_turn.as_ref().is_some_and(|(_turn, started_ms)| {
            started_ms.is_none_or(|started_ms| started_ms <= at_ms)
        })
    }

    /// Reads one line of the file, answering the request it states where it is a record of the
    /// file's own thread, or a billed search, stamped at or after `since_ms`. A record or search
    /// that cannot be read, or whose model cannot be established, is refused and logged.
    pub(crate) fn read_line(&mut self, line: &[u8], since_ms: u64) -> Option<CodexRolloutRequest> {
        // A line cut short as Codex writes it is read whole by the next pass.
        let line = serde_json::from_slice::<RolloutLine>(line).ok()?;
        let at_ms = line.timestamp.as_deref().and_then(read_unix_ms);
        let payload = line.payload?;
        match line.kind.as_deref()? {
            "session_meta" => {
                if self.thread.is_none() {
                    self.thread = read_payload(&payload).and_then(read_thread);
                }
                None
            }
            "turn_context" => {
                if let Some(TurnContextPayload {
                    turn_id: Some(turn_id),
                    model: Some(model),
                    effort,
                }) = read_payload(&payload)
                {
                    let effort = effort.and_then(|value| serde_json::from_str(value.get()).ok());
                    remember(&mut self.turn_models, (turn_id, model, effort), TURNS_KEPT);
                }
                None
            }
            TOKEN_USAGE_RECORD_KIND => self.read_record(&payload, at_ms, since_ms),
            RESPONSE_ITEM_KIND => self.read_search(&payload, at_ms, since_ms),
            "event_msg" => {
                if let Some(event) = read_payload::<EventPayload>(&payload) {
                    if event.kind.as_deref() == Some("raw_response_completed") {
                        let guardian = event.guardian?;
                        let at_ms = at_ms.filter(|time| *time >= since_ms)?;
                        return Some(CodexRolloutRequest {
                            turn_id: guardian.parent_turn_id,
                            model: guardian.model,
                            request_model: false,
                            effort: None,
                            at_ms,
                            tier: CodexRolloutTier::Snapshot(None),
                            charge: CodexRolloutCharge::Guardian {
                                response_id: event.response_id?,
                                counts: event.token_usage?.into(),
                                incomplete: guardian.incomplete_error,
                            },
                        });
                    }
                    self.read_event(event, at_ms, since_ms);
                }
                None
            }
            _ => None,
        }
    }

    // A record's request, where it is the file's own thread's and stamped at or after `since_ms`.
    fn read_record(
        &mut self,
        payload: &RawValue,
        at_ms: Option<u64>,
        since_ms: u64,
    ) -> Option<CodexRolloutRequest> {
        let thread = self.thread.as_ref()?;
        let Some(UsageRecordPayload {
            thread_id: Some(thread_id),
            turn_id: Some(turn_id),
            response_id: Some(response_id),
            model,
            usage: Some(usage),
        }) = read_payload(payload)
        else {
            refuse_record(
                &RecordRefusal {
                    field: "payload",
                    reason: "it lacks its thread, turn, response or usage, or a count is bad",
                },
                &thread.thread_id,
                None,
            );
            return None;
        };
        // A copied ancestor's record keeps its own thread.
        if thread_id != thread.thread_id {
            return None;
        }
        self.is_unreadable = false;
        remember(&mut self.recorded_turns, turn_id.clone(), TURNS_KEPT);
        let Some(at_ms) = at_ms else {
            refuse_record(
                &RecordRefusal {
                    field: "timestamp",
                    reason: "its line carries no time",
                },
                &thread_id,
                Some(&response_id),
            );
            return None;
        };
        let counts = usage.into();
        if at_ms < since_ms {
            return None;
        }
        self.price_on_turn(
            CodexRolloutCharge::Response {
                response_id,
                counts,
            },
            &turn_id,
            model.and_then(|value| serde_json::from_str::<ProviderToken>(value.get()).ok()),
            at_ms,
        )
    }

    // A billed search a `web_search_call` item of the file states, stamped at or after
    // `since_ms`; any other item, and a step that opens or finds in a page, charges nothing. A
    // search with no id is logged and skipped; one with no time or turn is refused.
    fn read_search(
        &self,
        payload: &RawValue,
        at_ms: Option<u64>,
        since_ms: u64,
    ) -> Option<CodexRolloutRequest> {
        // A search ahead of the file's own first settings snapshot is a copied ancestor's,
        // charged where its own thread made it.
        if !payload.get().starts_with(WEB_SEARCH_CALL_START) || !self.is_own_settings_seen {
            return None;
        }
        let thread = self.thread.as_ref()?;
        let item = read_payload::<ResponseItemPayload>(payload)?;
        let is_billed = item.kind.as_deref() == Some(WEB_SEARCH_CALL_TYPE)
            && item.action.and_then(|action| action.kind).as_deref() == Some(BILLED_SEARCH_ACTION);
        if !is_billed {
            return None;
        }
        let Some(search_id) = item.id.filter(|id| !id.is_empty()) else {
            tracing::warn!(
                conversation_id = thread.thread_id.as_str(),
                "a codex rollout web search names no id; it is not charged"
            );
            return None;
        };
        let refusal = match (at_ms, item.internal_chat_message_metadata_passthrough) {
            (None, _) => RecordRefusal {
                field: "timestamp",
                reason: "its line carries no time",
            },
            (
                Some(at_ms),
                Some(ItemMetadataPayload {
                    turn_id: Some(turn_id),
                }),
            ) => {
                if at_ms < since_ms {
                    return None;
                }
                return self.price_on_turn(
                    CodexRolloutCharge::Search { search_id },
                    &turn_id,
                    None,
                    at_ms,
                );
            }
            (Some(_at_ms), _) => RecordRefusal {
                field: "turn_id",
                reason: "its search names no turn",
            },
        };
        refuse_record(&refusal, &thread.thread_id, Some(&search_id));
        None
    }

    // Price at the request model when present. A context on this turn can supply
    // a missing price input, but never establish the request's own model.
    fn price_on_turn(
        &self,
        charge: CodexRolloutCharge,
        turn_id: &str,
        request: Option<ProviderToken>,
        at_ms: u64,
    ) -> Option<CodexRolloutRequest> {
        let thread = self.thread.as_ref()?;
        let context = self
            .turn_models
            .iter()
            .rev()
            .find(|(turn, _, _)| turn == turn_id);
        let request_model = request.is_some();
        let Some(model) = request
            .map(ProviderToken::into_string)
            .or_else(|| context.map(|(_, model, _)| model.clone()))
        else {
            let key = match &charge {
                CodexRolloutCharge::Guardian { response_id, .. }
                | CodexRolloutCharge::Response { response_id, .. } => response_id,
                CodexRolloutCharge::Search { search_id } => search_id,
            };
            refuse_record(
                &RecordRefusal {
                    field: "turn_id",
                    reason: "no turn context in its file names its turn",
                },
                &thread.thread_id,
                Some(key),
            );
            return None;
        };
        let tier = if thread.is_spawned_helper {
            CodexRolloutTier::RootThread
        } else {
            CodexRolloutTier::Snapshot(self.tier.clone())
        };
        Some(CodexRolloutRequest {
            turn_id: turn_id.to_owned(),
            effort: context
                .filter(|(_, selected, _)| {
                    *selected == model && matches!(charge, CodexRolloutCharge::Response { .. })
                })
                .and_then(|(_, _, effort)| effort.clone()),
            charge,
            model,
            request_model,
            tier,
            at_ms,
        })
    }

    // Takes the file's own settings snapshot's tier and its live turn, and marks the file
    // unreadable at a turn that settled from `since_ms` on with no record, once the file's own
    // snapshot was seen.
    fn read_event(&mut self, event: EventPayload, at_ms: Option<u64>, since_ms: u64) {
        let (Some(thread), Some(kind)) = (&self.thread, event.kind.as_deref()) else {
            return;
        };
        match kind {
            "thread_settings_applied" => {
                if event.thread_id.as_ref() == Some(&thread.thread_id) {
                    self.tier = event
                        .thread_settings
                        .and_then(|settings| settings.service_tier);
                    self.is_own_settings_seen = true;
                }
            }
            // Codex writes a turn's start and end under their older names and reads either.
            "task_started" | "turn_started" => {
                if let Some(turn_id) = event.turn_id
                    && self
                        .live_turn
                        .as_ref()
                        .is_none_or(|(live, _started_ms)| *live != turn_id)
                {
                    self.live_turn = Some((turn_id, at_ms));
                }
            }
            "turn_aborted" => {
                let is_live_ended = self.live_turn.as_ref().is_some_and(|(live, _started_ms)| {
                    event.turn_id.as_ref().is_none_or(|turn_id| turn_id == live)
                });
                if is_live_ended {
                    self.live_turn = None;
                }
            }
            "task_complete" | "turn_complete" => {
                if self.live_turn.as_ref().map(|(live, _started_ms)| live) == event.turn_id.as_ref()
                {
                    self.live_turn = None;
                }
                let is_since_start = at_ms.is_some_and(|at_ms| at_ms >= since_ms);
                if let Some(turn_id) = event.turn_id
                    && is_since_start
                    && self.is_own_settings_seen
                    && event.error.is_none()
                    && !self.recorded_turns.contains(&turn_id)
                {
                    self.is_unreadable = true;
                }
            }
            _ => {}
        }
    }
}

// `payload` read as one of the kinds the reader reads; `None` where it does not read so.
fn read_payload<Payload: DeserializeOwned>(payload: &RawValue) -> Option<Payload> {
    serde_json::from_str(payload.get()).ok()
}

// The thread a `session_meta` names, with the thread it came from and whether a spawned helper
// wrote it; `None` where it names no thread.
fn read_thread(meta: SessionMetaPayload) -> Option<CodexRolloutThread> {
    // Review charges come from their parent's forwarded records. Consolidation
    // belongs only to the payer, even when its metadata retains a parent.
    if crate::thread::ancestry::CodexInternalThread::read(
        meta.thread_source.as_deref(),
        meta.parent_thread_id.as_deref(),
    )
    .is_some()
    {
        return None;
    }
    let spawn = meta.spawn();
    let is_spawned_helper = spawn.is_some();
    let spawned_from = spawn
        .and_then(|spawn| spawn.get("parent_thread_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(CodexRolloutThread {
        thread_id: meta.id?,
        parent_thread_id: meta
            .parent_thread_id
            .or(spawned_from)
            .or(meta.forked_from_id),
        is_spawned_helper,
    })
}

// A rollout line's stamp, `YYYY-MM-DDTHH:MM:SS.sssZ`, in Unix milliseconds.
fn read_unix_ms(stamp: &str) -> Option<u64> {
    let timestamp = stamp.parse::<jiff::Timestamp>().ok()?;
    u64::try_from(timestamp.as_millisecond()).ok()
}

// Reports `refusal` of a usage record of `thread_id`, naming its response where read, never a
// count it carries.
fn refuse_record(refusal: &RecordRefusal, thread_id: &str, response_id: Option<&str>) {
    let mut details = Map::new();
    details.insert("threadId".to_owned(), json!(thread_id));
    if let Some(response_id) = response_id {
        details.insert("responseId".to_owned(), json!(response_id));
    }
    refusal.report(
        DESCRIPTOR.provider_id(),
        None,
        ROLLOUT_FILE,
        TOKEN_USAGE_RECORD_KIND,
        details,
    );
}
