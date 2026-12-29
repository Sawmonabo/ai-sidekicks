//! The paged transcript reads: `transcript.read`, the reasoning read and the child-run expansion,
//! each page held to the shared page budget. A continuing page carries the cursor to continue from
//! and at least one entry, but for a transcript page whose read passed over as many events standing
//! as no row as one request projects, its cursor then past them; a terminal page may be empty and
//! may still say where the window ended, which a client needs to open the live stream from exactly
//! there. The reasoning read names no principal: the caller is the authenticated connection.

use std::collections::HashSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::event::registry::SessionEventType;
use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::jsonrpc::byte_length::{fits_budget, json_utf8_byte_length};
use crate::jsonrpc::page::{PAGE_MAX_BYTES, fits_one_page};
use crate::run::id::RunId;
use crate::run::queue::{
    AgentQueueItemAdmittedPayload, AgentQueueItemCanceledPayload, AgentQueueItemSupersededPayload,
    QueueItemId,
};
use crate::run::state::RunState;
use crate::session::event_cursor::{
    EventCursor, SessionEventCursorUnresolvable, decode_event_cursor,
};
use crate::session::id::SessionId;
use crate::transcript::child_run_summary::refuse_self_parenting_run;
use crate::transcript::content::{
    TranscriptBodyReadRequest, TranscriptBodyReadResponse, TranscriptBodySource,
    TranscriptPatchCursor, TranscriptPatchFile, TranscriptPatchListRequest,
    TranscriptPatchListResponse, TranscriptRowContent,
};
use crate::transcript::limits::TRANSCRIPT_READ_LIMIT_MAX;
use crate::transcript::row::TranscriptReadRow;
use crate::transcript::run_facts::{
    RUN_STATE_EVENT_TYPES, RunStateEventType, TranscriptRunFacts, USER_MESSAGE_EVENT_TYPE,
};
use crate::transcript::turn_attribution::QUEUE_ITEM_ID_PAYLOAD_KEY;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::instant::WireInstant;
use crate::wire::integer::{BoundedInt, SafeInt, count_bound};
use crate::wire::list::BoundedVec;
use crate::wire::text::{BoundedText, FreeFormText};
use crate::wire::{False, True, literal};

/// Refuses entries that go backwards in sequence: a page runs oldest to newest, nondecreasing.
fn require_nondecreasing_sequence<T>(
    entries: &[T],
    sequence_of: impl Fn(&T) -> u64,
) -> garde::Result {
    for (index, pair) in entries.windows(2).enumerate() {
        let (previous, current) = (sequence_of(&pair[0]), sequence_of(&pair[1]));
        if current < previous {
            return Err(garde::Error::new(format!(
                "entries run oldest to newest: entry {} goes back in sequence, so this page is \
                 out of order",
                index + 1
            )));
        }
    }
    Ok(())
}

/// Holds a window's rows: they run oldest to newest and fit the page budget left beside `runs`,
/// which rides in the same frame.
fn require_window_rows(
    entries: &[TranscriptReadRow],
    runs: &[TranscriptRunFacts],
) -> garde::Result {
    let runs_bytes = json_utf8_byte_length(&runs)
        // serde's message can quote a value, so the failure is named, never carried.
        .map_err(|_unquoted| garde::Error::new("the runs do not serialize as JSON"))?;
    fits_budget(&entries, PAGE_MAX_BYTES.saturating_sub(runs_bytes))?;
    require_nondecreasing_sequence(entries, |entry| entry.sequence().get())
}

/// Holds `runs` to one fact per run the entries name and no other: a run named twice leaves a
/// client to choose, a fact no entry names is a run the window never shows, and an entry whose run
/// has none would draw its header from nothing.
fn require_one_fact_per_named_run(
    runs: &[TranscriptRunFacts],
    entries: &[TranscriptReadRow],
) -> garde::Result {
    let named_run_ids: HashSet<&RunId> = entries
        .iter()
        .filter_map(TranscriptReadRow::run_id)
        .collect();
    let mut fact_run_ids = HashSet::new();
    for facts in runs {
        if !fact_run_ids.insert(&facts.run_id) {
            return Err(garde::Error::new("runs names one run twice"));
        }
        if !named_run_ids.contains(&facts.run_id) {
            return Err(garde::Error::new("runs carries a run no entry names"));
        }
    }
    if entries
        .iter()
        .filter_map(TranscriptReadRow::run_id)
        .any(|run_id| !fact_run_ids.contains(run_id))
    {
        return Err(garde::Error::new(
            "an entry names a run that runs carries no facts for",
        ));
    }
    Ok(())
}

/// Validate the rows against the requested run and the earlier runs of that same helper on this
/// page. A summarized child belongs under its parent. A receipt keeps the run that took the
/// message, even if the message itself was on a previous page of this child.
fn require_entries_to_belong_to_run(
    run_id: &RunId,
    earlier: &[RunId],
    entries: &[TranscriptReadRow],
) -> garde::Result {
    let own: HashSet<_> = earlier.iter().collect();
    if own.len() != earlier.len() || own.contains(run_id) {
        return Err(garde::Error::new("an expansion names a run twice"));
    }
    let mut named = HashSet::new();
    for entry in entries {
        let Some(id) = entry.run_id() else { continue };
        let owner = if id == run_id || own.contains(id) {
            id
        } else if let Some(child) = entry.child_run_summary()
            && (&child.parent_run_id == run_id || own.contains(&child.parent_run_id))
        {
            &child.parent_run_id
        } else if child_queue_outcome(entry).is_some() {
            continue;
        } else {
            return Err(garde::Error::new(
                "a child-run expansion contains a row from another conversation",
            ));
        };
        named.insert(owner);
    }
    if !own.is_subset(&named) {
        return Err(garde::Error::new(
            "an expansion names an earlier run with no rows",
        ));
    }
    Ok(())
}

/// How many rows a read may ask for: 1 to [`TRANSCRIPT_READ_LIMIT_MAX`].
pub type TranscriptReadLimit = BoundedInt<1, { count_bound(TRANSCRIPT_READ_LIMIT_MAX) }>;

/// Refuses an anchored read that also names `afterCursor` or `beforeCursor`: the anchor alone
/// decides where its window stands.
fn require_anchor_alone(
    around_cursor: Option<&EventCursor>,
    after_cursor: Option<&EventCursor>,
    before_cursor: Option<&EventCursor>,
) -> garde::Result {
    if around_cursor.is_some() && (after_cursor.is_some() || before_cursor.is_some()) {
        return Err(garde::Error::new(
            "aroundCursor stands alone: a read anchored at one row names no afterCursor or \
             beforeCursor",
        ));
    }
    Ok(())
}

/// A bounded read window over one session's transcript. A cursor is a position in the log, and
/// the cursor an event carries is the position right after it: `afterCursor` answers the events
/// after its position and `beforeCursor` those before it, so a page before a window's head and the
/// stream after it meet with nothing missed or repeated. `aroundCursor` names one row by its cursor
/// and answers the window around it, that row always among the entries, or refuses the read with
/// `transcript.row.notFound` when no row stands there; its page continues as a `beforeCursor`
/// page does, `nextCursor` toward the start, and the rows after it are read from its newest row's
/// cursor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TranscriptReadRequest {
    /// The session.
    pub session_id: SessionId,
    /// Answer the events after this position.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "EventCursor")]
    pub after_cursor: Option<EventCursor>,
    /// Answer the events before this position.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "EventCursor")]
    pub before_cursor: Option<EventCursor>,
    /// Answer the window around the row at this cursor, refused when no row stands there.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "EventCursor")]
    #[garde(custom(|around_cursor: &Option<EventCursor>, (): &()| {
        require_anchor_alone(
            around_cursor.as_ref(),
            self.after_cursor.as_ref(),
            self.before_cursor.as_ref(),
        )
    }))]
    pub around_cursor: Option<EventCursor>,
    /// The most rows to answer.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "TranscriptReadLimit")]
    pub limit: Option<TranscriptReadLimit>,
}

/// A page's rows, `MIN` to [`TRANSCRIPT_READ_LIMIT_MAX`] of them.
pub type ReadEntries<const MIN: usize> =
    BoundedVec<TranscriptReadRow, MIN, TRANSCRIPT_READ_LIMIT_MAX>;

/// The facts of a window's runs, at most one per row.
pub type WindowRunFacts = BoundedVec<TranscriptRunFacts, 0, TRANSCRIPT_READ_LIMIT_MAX>;

/// A read window with more after it, and the cursor to continue from: at least one row, unless the
/// read passed over as many events standing as no row as one request projects, its cursor then past
/// them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
#[garde(allow_unvalidated)]
pub struct TranscriptReadContinuing {
    /// The rows, oldest first, within the page budget the runs leave.
    #[garde(dive)]
    #[garde(custom(|entries: &ReadEntries<0>, (): &()| {
        require_window_rows(entries.as_slice(), self.runs.as_slice())
    }))]
    pub entries: ReadEntries<0>,
    /// The facts of each run the entries name, folded over the whole log, one per run.
    #[garde(custom(|runs: &WindowRunFacts, (): &()| {
        require_one_fact_per_named_run(runs.as_slice(), self.entries.as_slice())
    }))]
    pub runs: WindowRunFacts,
    /// More rows follow.
    pub has_more: True,
    /// Where to continue.
    pub next_cursor: EventCursor,
    /// The newest event the page's rows joined their pieces through. A reader opens its stream at
    /// the earliest page's, so a piece stored after it reaches the reader on the stream, placed in
    /// its row by its offset.
    pub joined_through: EventCursor,
}

/// The last read window: possibly empty, and possibly saying where the window ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
#[garde(allow_unvalidated)]
pub struct TranscriptReadTerminal {
    /// The rows, oldest first, within the page budget the runs leave.
    #[garde(dive)]
    #[garde(custom(|entries: &ReadEntries<0>, (): &()| {
        require_window_rows(entries.as_slice(), self.runs.as_slice())
    }))]
    pub entries: ReadEntries<0>,
    /// The facts of each run the entries name, folded over the whole log, one per run.
    #[garde(custom(|runs: &WindowRunFacts, (): &()| {
        require_one_fact_per_named_run(runs.as_slice(), self.entries.as_slice())
    }))]
    pub runs: WindowRunFacts,
    /// No rows follow.
    pub has_more: False,
    /// Where the window ended.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "EventCursor")]
    pub next_cursor: Option<EventCursor>,
    /// The newest event the page's rows joined their pieces through; absent on a session with no
    /// readable event.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "EventCursor")]
    pub joined_through: Option<EventCursor>,
}

/// One read window, split on `hasMore`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
pub enum TranscriptReadResponse {
    /// More rows follow.
    Continuing(#[garde(dive)] TranscriptReadContinuing),
    /// The last window.
    Terminal(#[garde(dive)] TranscriptReadTerminal),
}

ts_constants! {
    /// The most entries one reasoning page carries. Durable reasoning is summary-first, so a reply
    /// needing more has stopped being a summary.
    pub const REASONING_SURFACE_ENTRIES_MAX: usize = 256;
    /// The longest one reasoning entry's `content`, in code points.
    pub const REASONING_ENTRY_CONTENT_MAX_LEN: usize = 16_384;
    /// Every `agent.run.<state>` event type, in the order the states are declared.
    RUN_STATE_EVENT_TYPES = RUN_STATE_EVENT_TYPES;
    /// Changes to a receipt that leave the conversation itself unchanged.
    pub const USAGE_RECEIPT_EVENT_TYPES: [SessionEventType; 3] = [
        SessionEventType::UsageTokenCountRecorded,
        SessionEventType::UsageCostUpdated,
        SessionEventType::UsageRunAttributed,
    ];
    /// The type of a person's message, which is never a run's own event even when it steers one.
    USER_MESSAGE_EVENT_TYPE = USER_MESSAGE_EVENT_TYPE;
}

/// A run's reasoning, from `afterCursor` when continuing. The cursor is an event position, since a
/// reasoning entry is projected from the run's events.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TranscriptReasoningReadRequest {
    /// The run.
    pub run_id: RunId,
    /// Continue after this position.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "EventCursor")]
    pub after_cursor: Option<EventCursor>,
}

/// One reasoning entry: consecutive pieces of one reasoning row, joined, up to one entry's cap. A
/// text longer than that spans consecutive entries of the same row, which a reader joins.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ReasoningEntry {
    /// The sequence of the last event it holds, so a page continues exactly after it.
    pub sequence: SafeInt<0>,
    /// The row it belongs to: the id of the row's first event.
    pub row_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// The reasoning text, whitespace kept as the provider sent it.
    pub content: BoundedText<1, REASONING_ENTRY_CONTENT_MAX_LEN>,
    /// When it was produced.
    #[garde(dive)]
    pub timestamp: WireInstant,
}

literal! {
    /// The `available` word of a reasoning reply.
    pub enum ReasoningAvailable = "available";

    /// The `unavailable` word of a reasoning reply.
    pub enum ReasoningUnavailable = "unavailable";
}

/// Holds a reasoning page to the page budget and to sequence order.
fn require_reasoning_page(entries: &[ReasoningEntry]) -> garde::Result {
    fits_one_page(&entries, &())?;
    require_nondecreasing_sequence(entries, |entry| entry.sequence.get())
}

/// A reasoning page's entries, `MIN` to [`REASONING_SURFACE_ENTRIES_MAX`] of them.
pub type ReasoningEntries<const MIN: usize> =
    BoundedVec<ReasoningEntry, MIN, REASONING_SURFACE_ENTRIES_MAX>;

/// A reasoning page with more after it: at least one entry, and the cursor to continue from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
#[garde(allow_unvalidated)]
pub struct ReasoningSurfaceContinuing {
    /// The reasoning is readable.
    pub availability: ReasoningAvailable,
    /// The entries, oldest first.
    #[garde(dive)]
    #[garde(custom(|entries: &ReasoningEntries<1>, (): &()| {
        require_reasoning_page(entries.as_slice())
    }))]
    #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
    pub reasoning_entries: ReasoningEntries<1>,
    /// More entries follow.
    pub has_more: True,
    /// Where to continue.
    pub next_cursor: EventCursor,
}

/// The last reasoning page. It may be empty: a caller re-asking from the end has reached the end
/// of something that exists, which is not `unavailable`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
#[garde(allow_unvalidated)]
pub struct ReasoningSurfaceTerminal {
    /// The reasoning is readable.
    pub availability: ReasoningAvailable,
    /// The entries, oldest first.
    #[garde(dive)]
    #[garde(custom(|entries: &ReasoningEntries<0>, (): &()| {
        require_reasoning_page(entries.as_slice())
    }))]
    #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
    pub reasoning_entries: ReasoningEntries<0>,
    /// No entries follow.
    pub has_more: False,
    /// Where the page ended.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "EventCursor")]
    pub next_cursor: Option<EventCursor>,
}

/// The run has no readable reasoning.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
#[garde(allow_unvalidated)]
pub struct ReasoningSurfaceUnavailable {
    /// The reasoning is not readable.
    pub availability: ReasoningUnavailable,
}

/// The reasoning reply: an `available` page, continuing or last, or `unavailable`, which carries
/// neither entries nor a cursor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
pub enum TranscriptReasoningReadResponse {
    /// More entries follow.
    Continuing(#[garde(dive)] ReasoningSurfaceContinuing),
    /// The last page.
    Terminal(#[garde(dive)] ReasoningSurfaceTerminal),
    /// No reasoning.
    Unavailable(#[garde(dive)] ReasoningSurfaceUnavailable),
}

/// Expands a child conversation through the requested run, including earlier runs on the same
/// provider helper. Continue from `afterCursor` when the previous expansion did not reach the end.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TranscriptChildRunExpandRequest {
    /// The child run.
    pub run_id: RunId,
    /// Continue after this position.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "EventCursor")]
    pub after_cursor: Option<EventCursor>,
}

/// Earlier runs actually represented on an expansion page, at most one per row.
pub type EarlierRunIds = BoundedVec<RunId, 0, TRANSCRIPT_READ_LIMIT_MAX>;

/// The recorded outcomes that retire a waiting message from a child transcript.
pub const CHILD_QUEUE_OUTCOMES: [SessionEventType; 3] = [
    SessionEventType::AgentQueueItemAdmitted,
    SessionEventType::AgentQueueItemCanceled,
    SessionEventType::AgentQueueItemSuperseded,
];

/// The session and queue item of a person's message on this child's page.
pub fn child_queue_send(entry: &TranscriptReadRow) -> Option<(SessionId, QueueItemId)> {
    let TranscriptReadRow::Run(row) = entry else {
        return None;
    };
    if row.event_type.as_str() != USER_MESSAGE_EVENT_TYPE
        || row.category != SessionEventType::UserMessageSent.category()
    {
        return None;
    }
    let id = row.payload.get(QUEUE_ITEM_ID_PAYLOAD_KEY)?.as_str()?;
    Some((row.session_id, QueueItemId::new(id).ok()?))
}

/// The queue item whose recorded outcome this is, with the accepting run still on an admission.
pub fn child_queue_outcome(entry: &TranscriptReadRow) -> Option<(SessionId, QueueItemId)> {
    let admitted = SessionEventType::AgentQueueItemAdmitted;
    match entry {
        TranscriptReadRow::Run(row)
            if row.event_type.as_str() == admitted.as_str()
                && row.category == admitted.category()
                && matches!(row.content, TranscriptRowContent::Unavailable { .. }) =>
        {
            let receipt = AgentQueueItemAdmittedPayload::deserialize(&row.payload).ok()?;
            (row.session_id == receipt.session_id && row.run_id == receipt.run_id)
                .then_some((row.session_id, receipt.queue_item_id))
        }
        TranscriptReadRow::General(row)
            if row.category == admitted.category()
                && matches!(row.content, TranscriptRowContent::Unavailable { .. }) =>
        {
            let kind = row.event_type.as_str();
            let (session, item) = if kind == SessionEventType::AgentQueueItemCanceled.as_str() {
                let canceled = AgentQueueItemCanceledPayload::deserialize(&row.payload).ok()?;
                (canceled.session_id, canceled.queue_item_id)
            } else if kind == SessionEventType::AgentQueueItemSuperseded.as_str() {
                let edited = AgentQueueItemSupersededPayload::deserialize(&row.payload).ok()?;
                (edited.session_id, edited.queue_item_id)
            } else {
                return None;
            };
            (row.session_id == session).then_some((session, item))
        }
        TranscriptReadRow::RollbackBoundary(_)
        | TranscriptReadRow::Run(_)
        | TranscriptReadRow::General(_) => None,
    }
}

/// Holds an expansion's rows to the page budget, sequence order and the child's conversation.
fn require_expansion_rows(
    run_id: &RunId,
    earlier: &[RunId],
    entries: &[TranscriptReadRow],
) -> garde::Result {
    let earlier_bytes = json_utf8_byte_length(&earlier)
        .map_err(|_unquoted| garde::Error::new("the earlier run ids do not serialize as JSON"))?;
    fits_budget(&entries, PAGE_MAX_BYTES.saturating_sub(earlier_bytes))?;
    require_nondecreasing_sequence(entries, |entry| entry.sequence().get())?;
    require_entries_to_belong_to_run(run_id, earlier, entries)
}

/// Declares one arm of the child-run expansion, the members both arms share written once.
macro_rules! child_run_expand_arm {
    (
        $(#[doc = $doc:literal])+
        $name:ident $(with $outcomes:ident)? {
            $($arm_member:tt)*
        }
    ) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        #[schemars(inline)]
        #[garde(allow_unvalidated)]
        pub struct $name {
            /// The child run.
            pub run_id: RunId,
            /// The run that started it; never the child itself.
            #[garde(custom(|parent_run_id: &RunId, (): &()| {
                refuse_self_parenting_run(&self.run_id, parent_run_id)
            }))]
            #[schemars(extend("type" = "string", "not" = { "const": { "$data": "1/runId" } }))]
            pub parent_run_id: RunId,
            /// The child's state.
            pub state: RunState,
            /// Earlier own runs of this provider helper represented on this page.
            #[schemars(extend("uniqueItems" = true))]
            pub earlier_run_ids: EarlierRunIds,
            /// The child's rows, oldest first, each with its body and original attribution.
            #[garde(dive)]
            #[garde(custom(|entries: &ReadEntries<0>, (): &()| {
                require_expansion_rows(&self.run_id, self.earlier_run_ids.as_slice(), entries.as_slice())
            }))]
            #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES, "not" = { "contains": {
                "type": "object",
                "properties": { "runId": { "not": { "anyOf": [
                    { "const": { "$data": "3/runId" } },
                    { "enum": { "$data": "3/earlierRunIds" } }
                ] } } },
                "required": ["runId"],
                "not": { "anyOf": [{
                    "type": "object",
                    "properties": { "childRunSummary": {
                        "type": "object",
                        "properties": { "parentRunId": { "anyOf": [
                            { "const": { "$data": "4/runId" } },
                            { "enum": { "$data": "4/earlierRunIds" } }
                        ] } },
                        "required": ["parentRunId"],
                    } },
                    "required": ["childRunSummary"],
                }, carrier_admission_rule()] },
            } }))]
            pub entries: ReadEntries<0>,
            $($arm_member)*
            $(
                /// Later receipts, removals and replacements for messages on this page, through
                /// `joinedThrough`. They leave `nextCursor` at the end of the page.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "ReadEntries<1>", extend(
                    "maxJsonBytes" = PAGE_MAX_BYTES,
                    "not" = { "contains": {
                        "type": "object",
                        "properties": { "type": { "not": {
                            "enum": CHILD_QUEUE_OUTCOMES.map(SessionEventType::as_str)
                        } } }
                    } }
                ))]
                #[garde(dive)]
                #[garde(custom(|outcomes: &Option<ReadEntries<1>>, (): &()| {
                    self.require_queue_outcomes(outcomes.as_ref())
                }))]
                pub $outcomes: Option<ReadEntries<1>>,
            )?
        }
    };
}

// Only an admission without a body can carry the identity of another accepting run.
fn carrier_admission_rule() -> serde_json::Value {
    let admitted = SessionEventType::AgentQueueItemAdmitted;
    serde_json::json!({
        "type": "object",
        "properties": {
            "type": { "const": admitted.as_str() },
            "category": { "const": admitted.category() },
            "content": {
                "type": "object",
                "properties": { "status": { "const": "unavailable" } },
                "required": ["status"]
            },
            "payload": {
                "type": "object",
                "properties": {
                    "runId": { "const": { "$data": "2/runId" } },
                    "sessionId": { "const": { "$data": "2/sessionId" } },
                    "childRunId": {
                        "type": "string",
                        "pattern": crate::wire::id::UUID_TEXT_FORM_PATTERN
                    },
                    "queueItemId": {
                        "type": "string",
                        "pattern": crate::wire::id::UUID_TEXT_FORM_PATTERN
                    },
                    "state": { "const": crate::run::queue::AgentQueueItemAdmittedState::Value }
                },
                "required": ["runId", "sessionId", "queueItemId", "state"],
                "additionalProperties": false
            }
        },
        "required": ["type", "category", "payload", "content"]
    })
}

child_run_expand_arm! {
    /// An expansion with more after it, and the cursor to continue from: at least one row, unless
    /// the read passed over as many events standing as no row as one request projects, its cursor
    /// then past them.
    TranscriptChildRunExpandContinuing with queue_outcomes {
        /// More rows follow.
        pub has_more: True,
        /// Where to continue.
        pub next_cursor: EventCursor,
        /// The newest event the page's rows joined their pieces through.
        pub joined_through: EventCursor,
    }
}

impl TranscriptChildRunExpandContinuing {
    fn require_queue_outcomes(&self, outcomes: Option<&ReadEntries<1>>) -> garde::Result {
        let Some(outcomes) = outcomes else {
            return Ok(());
        };
        let entries = self.entries.as_slice();
        let outcomes = outcomes.as_slice();
        if entries.len() + outcomes.len() > TRANSCRIPT_READ_LIMIT_MAX {
            return Err(garde::Error::new("too many child rows with queue outcomes"));
        }
        fits_budget(&(&self.earlier_run_ids, entries, outcomes), PAGE_MAX_BYTES)?;
        let mut waiting: HashSet<_> = entries.iter().filter_map(child_queue_send).collect();
        for item in entries.iter().filter_map(child_queue_outcome) {
            waiting.remove(&item);
        }
        let mut after =
            decode_event_cursor(&self.next_cursor).map_err(|SessionEventCursorUnresolvable| {
                garde::Error::new("invalid child page cursor")
            })?;
        let head = decode_event_cursor(&self.joined_through).map_err(
            |SessionEventCursorUnresolvable| garde::Error::new("invalid child page head"),
        )?;
        for row in outcomes {
            let sequence = i64::from(row.sequence());
            if sequence <= after
                || sequence > head
                || !child_queue_outcome(row).is_some_and(|item| waiting.remove(&item))
            {
                return Err(garde::Error::new("unexpected child queue outcome"));
            }
            after = sequence;
        }
        Ok(())
    }
}

child_run_expand_arm! {
    /// The last expansion page: possibly empty, and possibly saying where it ended.
    TranscriptChildRunExpandTerminal {
        /// No rows follow.
        pub has_more: False,
        /// Where the expansion ended.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "EventCursor")]
        pub next_cursor: Option<EventCursor>,
        /// The newest event the page's rows joined their pieces through; absent on a session with
        /// no readable event.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "EventCursor")]
        pub joined_through: Option<EventCursor>,
    }
}

/// The expansion, split on `hasMore` like the read window: a long-running child run can produce
/// more rows than fit one frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
pub enum TranscriptChildRunExpandResponse {
    /// More rows follow.
    Continuing(#[garde(dive)] TranscriptChildRunExpandContinuing),
    /// The last page.
    Terminal(#[garde(dive)] TranscriptChildRunExpandTerminal),
}

/// The module's TypeScript face: the transcript reads, and the run facts a window serves, whose
/// reader is hand-written.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "transcript/operations",
    doc: "The transcript reads: `transcript.read`, the reasoning read and the child-run \
          expansion, each page held to the shared page budget; the run facts a window serves; and \
          the reads of a row's large body and of a tool call's left-out patches.",
    definitions: &[
        Definition::read::<RunStateEventType>(),
        Definition::read::<TranscriptRunFacts>(),
        Definition::read::<TranscriptBodySource>(),
        Definition::read::<TranscriptBodyReadRequest>().checked(),
        Definition::read::<TranscriptBodyReadResponse>().checked(),
        Definition::read::<TranscriptPatchCursor>(),
        Definition::read::<TranscriptPatchListRequest>(),
        Definition::read::<TranscriptPatchFile>(),
        Definition::read::<TranscriptPatchListResponse>(),
        Definition::read::<TranscriptReadRequest>().checked(),
        Definition::read::<TranscriptReadResponse>().checked(),
        Definition::read::<TranscriptReasoningReadRequest>(),
        Definition::read::<ReasoningEntry>(),
        Definition::read::<TranscriptReasoningReadResponse>(),
        Definition::read::<TranscriptChildRunExpandRequest>(),
        Definition::read::<TranscriptChildRunExpandResponse>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
