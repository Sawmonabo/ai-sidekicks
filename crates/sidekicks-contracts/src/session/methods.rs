//! Session reads, subscriptions and actions, including search and conversion reports.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{IntoStaticStr, VariantArray};

use crate::event::envelope::EventEnvelope;
use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::free_form_string::FilesystemPath;
use crate::jsonrpc::page::{PAGE_MAX_BYTES, fits_one_page};
use crate::machine::settings::MACHINE_SETTINGS_NAME_MAX_LEN;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::place::Place;
use crate::project::ProjectId;
use crate::session::controls::events::{SessionAddedFolder, SessionWaitingChange};
use crate::session::controls::methods::{PermissionLevel, SessionMode};
use crate::session::convert::{
    SessionConversionSkippedFileListRequest, SessionConversionSkippedFileListResponse,
};
use crate::session::draft::{HeldSessionDraft, SessionAttachmentSummary};
use crate::session::event_cursor::EventCursor;
use crate::session::id::SessionId;
use crate::session::live_run::SessionLiveRun;
use crate::session::name::SESSION_NAME_MAX_LEN;
use crate::session::recap::{SessionRecapRequest, SessionRecapResponse};
use crate::session::search::{
    SESSION_SEARCH_HIT_LINE_MAX_LEN, SESSION_SEARCH_PAGE_LIMIT_MAX, SESSION_SEARCH_QUERY_MAX_LEN,
};
use crate::tag::TagList;
use crate::transcript::child_run_summary::ChildRunSummary;
use crate::transcript::content::{BlockCutFailure, BlockStarts, TranscriptRowContent};
use crate::transcript::row::TranscriptRunStamp;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::instant::WireInstant;
use crate::wire::integer::{BoundedInt, SafeInt, count_bound};
use crate::wire::list::{BoundedVec, ListKey, UniqueList};
use crate::wire::text::{BoundedText, FreeFormText, NulFreeText, branded_text};
use crate::wire::{False, Never, True};
use crate::workflow::definition::document::WorkflowDefinitionId;

mod stream;

pub use stream::{SessionEventSubscribeRequest, SessionStreamFrame};

/// Where a session is in its lifecycle.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
    IntoStaticStr,
    VariantArray,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum SessionState {
    /// Being made.
    Provisioning,
    /// Taking work.
    Active,
    /// Put aside; reactivated on request.
    Archived,
    /// Ended; takes no change.
    Closed,
    /// Being deleted.
    PurgeRequested,
}

/// A managed chat or a project in an attached repository, read anew after conversion.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
    IntoStaticStr,
    VariantArray,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum SessionShape {
    /// A managed workspace.
    Chat,
    /// An attached repository.
    Project,
}

ts_constants! {
    /// The words a chat with no name reads by where no first message stands in for one.
    pub const UNTITLED_CHAT_NAME: &str = "New chat";
    /// The words a project session with no name reads by where no first message stands in for one.
    pub const UNTITLED_PROJECT_NAME: &str = "New session";
}

/// The working-folder move a session's next run boundary applies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct SessionPendingWorkingFolder {
    /// The folder it moves to.
    pub path: FilesystemPath,
}

/// One session as `session.read` answers it. Its tags fit the shared page budget.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionRecord {
    /// The session.
    pub id: SessionId,
    /// The workflow whose unattended runs this session holds.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorkflowDefinitionId")]
    pub workflow_definition_id: Option<WorkflowDefinitionId>,
    /// Its lifecycle state.
    pub state: SessionState,
    /// Its shape.
    pub shape: SessionShape,
    /// Where it runs, written at its creation and never changed; absent on macOS and Linux.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Place")]
    pub place: Option<Place>,
    /// Its name; absent while untitled, when a surface shows its first message.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_NAME_MAX_LEN>")]
    pub name: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    /// Whether the person muted its notifications.
    pub muted: bool,
    /// The move its next run boundary applies, or `null` when none waits.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<SessionPendingWorkingFolder>")]
    pub pending_working_folder: Option<SessionPendingWorkingFolder>,
    /// When it was made.
    #[garde(dive)]
    pub created_at: WireInstant,
    /// When it last changed.
    #[garde(dive)]
    pub updated_at: WireInstant,
    /// The unsent composer draft, whole, with the revision a save carries back; an empty draft at
    /// revision 0 before any draft was held.
    pub held_draft: HeldSessionDraft,
    /// The whole staged set of files, so every device opens the same half-written message.
    pub attachments: Vec<SessionAttachmentSummary>,
    /// The session's own bound on the steps one turn may take; absent where the person set none,
    /// and the machine's Runtime value applies.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub max_steps_per_turn: Option<SafeInt<1>>,
    /// Local speaking voice preference. Absent when following the app default.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<MACHINE_SETTINGS_NAME_MAX_LEN>")]
    pub call_voice: Option<FreeFormText<MACHINE_SETTINGS_NAME_MAX_LEN>>,
    /// The level it runs at, as the level control reads it.
    pub permission_level: PermissionLevel,
    /// Whether its next turns plan or build, as the mode control reads it.
    pub session_mode: SessionMode,
    /// The changes to its level and rules its provider process has not taken, empty when none
    /// waits; every entry clears when the process is relaunched at its next idle moment.
    #[garde(dive)]
    pub waiting_changes: Vec<SessionWaitingChange>,
    /// The folders outside its worktree that the person's own provider settings, or their
    /// administrator's, let it write, as its provider last reported them; empty where none does or
    /// none was reported yet.
    pub added_folders: Vec<SessionAddedFolder>,
    /// The inboxes answering now. The context stream replaces this list as listeners change.
    #[garde(dive)]
    pub addresses: SessionAddresses,
    /// Its tags as first written, in the order of their case fold.
    #[garde(dive, custom(fits_one_page))]
    #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
    pub tags: TagList,
}

/// The session's live inbox addresses, one per place with its own place first when available.
pub type SessionAddresses = UniqueList<SessionAddress, 0, { usize::MAX }>;

/// One inbox the daemon holds for a session. Its place is omitted without a WSL 2 distribution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionAddress {
    /// The place.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Place")]
    pub place: Option<Place>,
    /// The inbox's address, in that place's own form.
    pub address: FilesystemPath,
}

impl ListKey for SessionAddress {
    type Key = Option<Place>;
    const KEY_MEMBER: Option<&'static str> = Some("place");

    fn list_key(&self) -> Option<Place> {
        self.place.clone()
    }

    // An address carries no rule its read does not hold.
    fn validate_item(&self, _parent: &mut dyn FnMut() -> garde::Path, _report: &mut garde::Report) {
    }
}

/// The session `session.read` answers with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionReadRequest {
    /// The session.
    pub session_id: SessionId,
}

/// Whether this machine holds the session named in an address.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionExistsResponse {
    /// The session has a row on this machine.
    pub exists: bool,
}

/// One event of the session's log a `session.read` carries whole, at the position the stream
/// delivers it at.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionStandingEvent {
    /// Its position.
    pub cursor: EventCursor,
    /// The event.
    #[garde(dive)]
    pub event: EventEnvelope,
}

/// A session's transcript cursors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct SessionTranscriptCursors {
    /// The position just before the oldest surviving event, so a read after it misses none.
    pub earliest: EventCursor,
    /// The newest position.
    pub latest: EventCursor,
}

/// The `session.read` result: the session, its transcript cursors, its runs not yet ended and its
/// standing events. A reader opens its window at `latest`; the live runs and the standing events
/// give it what the events above that window settled.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionReadResponse {
    /// The session.
    #[garde(dive)]
    pub session: SessionRecord,
    /// Its transcript cursors.
    pub transcript_cursors: SessionTranscriptCursors,
    /// Every run not yet ended, with the state it is in now, so a window opened below a run's
    /// earlier events still knows whether that run is working or waiting.
    #[garde(dive)]
    pub live_runs: Vec<SessionLiveRun>,
    /// The events a reader keeps a standing fact from, in sequence order, so a window opened below
    /// them still reads those facts: the newest of each kind and subject, and each notice that
    /// still stands.
    #[garde(dive)]
    pub standing_events: Vec<SessionStandingEvent>,
}

/// A log event and the transcript updates it delivers at its cursor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionStreamChange {
    /// The event's position.
    pub cursor: EventCursor,
    /// The event, as its envelope, so a type this reader does not know still parses.
    #[garde(dive)]
    pub event: EventEnvelope,
    /// The run stamp; absent on a session-level event.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "TranscriptRunStamp")]
    #[garde(dive)]
    pub run_stamp: Option<TranscriptRunStamp>,
    /// Task-list events intentionally omitted immediately before this change.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub skipped_before: Option<SafeInt<1>>,
    /// A whole body, including a tool completion, absent on fragments.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "TranscriptRowContent")]
    #[garde(dive)]
    pub content: Option<TranscriptRowContent>,
    /// A reply or reasoning fragment and where to place it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionStreamPiece")]
    #[garde(dive)]
    pub piece: Option<SessionStreamPiece>,
    /// On an event of a child run: the child's summary as of this event.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ChildRunSummary")]
    #[garde(dive)]
    pub child_run_summary: Option<ChildRunSummary>,
    /// The rows this event ends, each with the block starts it had not yet sent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BoundedVec<SessionStreamEndedRow, 1, { usize::MAX }>")]
    pub ended_rows: Option<BoundedVec<SessionStreamEndedRow, 1, { usize::MAX }>>,
}

/// One fragment placed by byte offset, so a page overlapping a stream never doubles text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionStreamPiece {
    /// The row: the id of its first event, which a read and `transcript.body.read` name it by.
    pub row_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// Where the piece's text starts in the row's whole body, as a UTF-8 byte offset.
    pub offset: SafeInt<0>,
    /// The piece's text, or its size alone when it is too large to travel inline.
    #[garde(dive)]
    pub content: TranscriptRowContent,
    /// Newly frozen block starts as UTF-16 offsets into the whole row.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BlockStarts")]
    pub block_starts: Option<BlockStarts>,
    /// Why the row's cut failed with this piece, after which its later pieces carry no starts.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BlockCutFailure")]
    pub block_cut_failure: Option<BlockCutFailure>,
}

/// A row an event ended, with the block starts its last pieces left unsent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionStreamEndedRow {
    /// The row: the id of its first event.
    pub row_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// Remaining starts as UTF-16 offsets into the whole row.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BlockStarts")]
    pub block_starts: Option<BlockStarts>,
    /// Why the cut of its last text failed; never beside starts.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BlockCutFailure")]
    pub block_cut_failure: Option<BlockCutFailure>,
}

/// The request of every verb that acts on one session and takes nothing else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTargetRequest {
    /// The session.
    pub session_id: SessionId,
}

/// The `session.rename` input. `null` clears the name, and the session reads as untitled again.
/// Renaming never renames the session's branch or worktree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionRenameRequest {
    /// The session.
    pub session_id: SessionId,
    /// The new name, or `null` to clear it.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<FreeFormText<SESSION_NAME_MAX_LEN>>")]
    pub name: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
}

/// The `session.rename` result: the name the session now holds, `null` when untitled.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionRenameResponse {
    /// The session.
    pub session_id: SessionId,
    /// The name, or `null`.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<FreeFormText<SESSION_NAME_MAX_LEN>>")]
    pub name: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
}

/// The longest `session.search` cursor accepted; a guard against pathological lengths.
const SESSION_SEARCH_CURSOR_MAX_LEN: usize = 256;

branded_text! {
    /// A daemon-issued position. Search again if the daemon refuses an expired cursor.
    pub struct SessionSearchCursor(1..=SESSION_SEARCH_CURSOR_MAX_LEN);
}

/// A list of at least one item, bounded only by the message cap.
type NonEmptyList<T> = BoundedVec<T, 1, { usize::MAX }>;

/// How many hits one `session.search` page may carry: 1 to [`SESSION_SEARCH_PAGE_LIMIT_MAX`].
pub type SessionSearchLimit = BoundedInt<1, { count_bound(SESSION_SEARCH_PAGE_LIMIT_MAX) }>;

/// Search session titles, messages, tool calls, groups and tags, including archived sessions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionSearchRequest {
    /// The text to find.
    pub query: FreeFormText<SESSION_SEARCH_QUERY_MAX_LEN>,
    /// Continue from this cursor.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionSearchCursor")]
    pub after_cursor: Option<SessionSearchCursor>,
    /// The most hits on one page; the default is the most.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionSearchLimit")]
    pub limit: Option<SessionSearchLimit>,
}

/// A matched stretch of a search hit's text, in UTF-16 code units: `start` inclusive, `end`
/// exclusive, ending after it starts.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SearchMatchRange {
    /// The first unit matched.
    pub start: SafeInt<0>,
    /// The unit after the last matched.
    #[garde(custom(|end: &SafeInt<1>, (): &()| {
        if end.get() > self.start.get() {
            Ok(())
        } else {
            Err(garde::Error::new("a match range ends after it starts"))
        }
    }))]
    #[schemars(extend("exclusiveMinimum" = { "$data": "1/start" }))]
    pub end: SafeInt<1>,
}

/// Refuses a range that starts before the one before it ends or ends past `text`, both in UTF-16
/// code units, so a hit's ranges run in order, never overlap, and sit inside the text they mark.
pub fn require_match_ranges_in_order_within(
    text: &str,
    match_ranges: &[SearchMatchRange],
) -> garde::Result {
    let text_length = text.encode_utf16().count() as u64;
    let mut previous_end = 0;
    for (index, range) in match_ranges.iter().enumerate() {
        if range.start.get() < previous_end || range.end.get() > text_length {
            return Err(garde::Error::new(format!(
                "match range {index} is out of order, overlaps the one before it, or ends past \
                 the text it marks"
            )));
        }
        previous_end = range.end.get();
    }
    Ok(())
}

/// One hit: the line of the message the match sits in, the matched stretches to mark, and the
/// message's cursor, which lands the transcript on it and loads whatever history that takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionSearchHit {
    /// The message's position.
    pub cursor: EventCursor,
    /// The line the match sits in.
    pub line: BoundedText<0, SESSION_SEARCH_HIT_LINE_MAX_LEN>,
    /// The matched stretches.
    #[garde(dive)]
    #[garde(custom(|match_ranges: &NonEmptyList<SearchMatchRange>, (): &()| {
        require_match_ranges_in_order_within(self.line.as_str(), match_ranges.as_slice())
    }))]
    pub match_ranges: NonEmptyList<SearchMatchRange>,
}

/// The hits in one session, under that session's name; an untitled session has no `name`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionSearchGroup {
    /// The session.
    pub session_id: SessionId,
    /// Its name.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_NAME_MAX_LEN>")]
    pub name: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    /// Its hits, best first.
    #[garde(dive)]
    pub hits: NonEmptyList<SessionSearchHit>,
}

/// Holds a search page to at most [`SESSION_SEARCH_PAGE_LIMIT_MAX`] hits across its groups and to
/// the page budget.
fn require_search_page(groups: &[SessionSearchGroup]) -> garde::Result {
    let hit_count: usize = groups.iter().map(|group| group.hits.as_slice().len()).sum();
    if hit_count > SESSION_SEARCH_PAGE_LIMIT_MAX {
        return Err(garde::Error::new(format!(
            "a page carries at most {SESSION_SEARCH_PAGE_LIMIT_MAX} hits"
        )));
    }
    fits_one_page(&groups, &())
}

/// A search page with more after it: at least one group, and the cursor to continue from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
#[garde(allow_unvalidated)]
pub struct SessionSearchContinuing {
    /// The hits grouped by session, sessions in the order of their best hit.
    #[garde(dive)]
    #[garde(custom(|groups: &NonEmptyList<SessionSearchGroup>, (): &()| {
        require_search_page(groups.as_slice())
    }))]
    #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
    pub groups: NonEmptyList<SessionSearchGroup>,
    /// More hits follow.
    pub has_more: True,
    /// Where to continue.
    pub next_cursor: SessionSearchCursor,
}

/// The last search page, possibly empty.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
#[garde(allow_unvalidated)]
pub struct SessionSearchTerminal {
    /// The hits grouped by session, sessions in the order of their best hit.
    #[garde(dive)]
    #[garde(custom(|groups: &Vec<SessionSearchGroup>, (): &()| require_search_page(groups)))]
    #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
    pub groups: Vec<SessionSearchGroup>,
    /// No hits follow.
    pub has_more: False,
}

/// One `session.search` page: hits grouped by session, each session's hits best first. A
/// session's hits stay on one page unless they alone overflow it; then the next page continues
/// that session under the same `sessionId`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
pub enum SessionSearchResponse {
    /// More hits follow.
    Continuing(#[garde(dive)] SessionSearchContinuing),
    /// The last page.
    Terminal(#[garde(dive)] SessionSearchTerminal),
}

macro_rules! file_search {
    ($name:ident, $id:ident: $kind:ty, $absent:ident) => {
        /// One target for the composer's file search.
        #[derive(
            Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
        )]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        #[schemars(inline)]
        #[garde(allow_unvalidated)]
        pub struct $name {
            /// The owner of the folder to search.
            pub $id: $kind,
            /// Never present. A search has exactly one owner.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "Never")]
            pub $absent: Option<Never>,
            /// The text after `@`, empty to list all files and folders.
            pub query: NulFreeText<SESSION_SEARCH_QUERY_MAX_LEN>,
        }
    };
}

file_search!(SessionFileSearchInSession, session_id: SessionId, project_id);
file_search!(SessionFileSearchInProject, project_id: ProjectId, session_id);

/// The `session.file.search` input. The daemon resolves the folder in its own place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
pub enum SessionFileSearchRequest {
    /// An existing session's working folder.
    Session(#[garde(dive)] SessionFileSearchInSession),
    /// The selected project's default checkout before first send.
    Project(#[garde(dive)] SessionFileSearchInProject),
}

/// What a `session.file.search` row names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, IntoStaticStr)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum SessionFileSearchEntryKind {
    /// A file.
    File,
    /// A folder.
    Folder,
}

/// One `session.file.search` row: a path relative to the working folder, and whether it names a
/// file or a folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionFileSearchEntry {
    /// The path, relative to the working folder.
    pub path: FilesystemPath,
    /// What it names.
    pub kind: SessionFileSearchEntryKind,
}

/// The `session.file.search` result: the matching files and folders, each path relative to the
/// working folder, best first, and how many files the query was matched against, never fewer than
/// the files it matched. A search that failed is an error, never an empty result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionFileSearchResponse {
    /// The files and folders, best first.
    #[garde(custom(|entries: &Vec<SessionFileSearchEntry>, (): &()| {
        let file_count = entries
            .iter()
            .filter(|entry| entry.kind == SessionFileSearchEntryKind::File)
            .count();
        if u64::try_from(file_count).is_ok_and(|count| count <= self.searched_file_count.get()) {
            Ok(())
        } else {
            Err(garde::Error::new("a file search cannot match more files than it searched"))
        }
    }))]
    pub entries: Vec<SessionFileSearchEntry>,
    /// How many files the query was matched against.
    pub searched_file_count: SafeInt<0>,
}

methods! {
    /// The `session.*` methods on one session, its searches and its conversion's skipped files.
    pub const SESSION_METHOD_DESCRIPTORS = [
        /// Checks a session address without reading its contents.
        SessionExists = query "session.exists" {
            mutating: false,
            params: SessionTargetRequest,
            result: SessionExistsResponse,
            refusals: [],
        },
        /// Reads one session.
        SessionRead = query "session.read" {
            mutating: false,
            params: SessionReadRequest,
            result: SessionReadResponse,
            refusals: [SessionNotFound],
        },
        /// Checks whether a session left unfocused is due for a recap.
        SessionRecap = mutation "session.recap" {
            mutating: true,
            params: SessionRecapRequest,
            result: SessionRecapResponse,
            refusals: [],
        },
        /// Renames a session, or clears its name.
        SessionRename = mutation "session.rename" {
            mutating: true,
            params: SessionRenameRequest,
            result: SessionRenameResponse,
            refusals: [SessionNotFound, SessionAlreadyClosed, SessionChangeRefused],
        },
        /// Archives a session.
        SessionArchive = mutation "session.archive" {
            mutating: true,
            params: SessionTargetRequest,
            result: EmptyPayload,
            refusals: [SessionNotFound, SessionAlreadyClosed, SessionChangeRefused],
        },
        /// Brings an archived session back.
        SessionReactivate = mutation "session.reactivate" {
            mutating: true,
            params: SessionTargetRequest,
            result: EmptyPayload,
            refusals: [SessionNotFound, SessionAlreadyClosed, SessionChangeRefused],
        },
        /// Closes a session.
        SessionClose = mutation "session.close" {
            mutating: true,
            params: SessionTargetRequest,
            result: EmptyPayload,
            refusals: [
                SessionNotFound,
                SessionAlreadyClosed,
                SessionChangeRefused,
                ProviderUnavailable,
                ProviderNotFound,
            ],
        },
        /// Pins a session.
        SessionPin = mutation "session.pin" {
            mutating: true,
            params: SessionTargetRequest,
            result: EmptyPayload,
            refusals: [SessionNotFound, SessionAlreadyClosed, SessionChangeRefused],
        },
        /// Unpins a session.
        SessionUnpin = mutation "session.unpin" {
            mutating: true,
            params: SessionTargetRequest,
            result: EmptyPayload,
            refusals: [SessionNotFound, SessionAlreadyClosed, SessionChangeRefused],
        },
        /// Mutes a session's notifications.
        SessionMute = mutation "session.mute" {
            mutating: true,
            params: SessionTargetRequest,
            result: EmptyPayload,
            refusals: [SessionNotFound, SessionAlreadyClosed, SessionChangeRefused],
        },
        /// Unmutes a session's notifications.
        SessionUnmute = mutation "session.unmute" {
            mutating: true,
            params: SessionTargetRequest,
            result: EmptyPayload,
            refusals: [SessionNotFound, SessionAlreadyClosed, SessionChangeRefused],
        },
        /// Restarts a session's provider.
        SessionRestart = mutation "session.restart" {
            mutating: true,
            params: SessionTargetRequest,
            result: EmptyPayload,
            refusals: [
                SessionNotFound,
                ProviderNotFound,
                ProviderUnavailable,
                ProviderCommandPathNotRunnable,
                ProviderCapabilityUnsupported,
                ProviderAccountNotAuthenticated,
                ProviderAccountSignInInFlight,
            ],
        },
        /// `Continue from here`: the session's last good point becomes its end, its damaged events
        /// are skipped from then on, and it takes new work again.
        SessionRecoveryContinue = mutation "session.recovery.continue" {
            mutating: true,
            params: SessionTargetRequest,
            result: EmptyPayload,
            refusals: [SessionNotFound, SessionRecoveryRefused],
        },
        /// `Delete session` on a session whose history is damaged, whose copy set aside before the
        /// repair stays, or on one whose create never finished: every row of it goes at once.
        SessionRecoveryDelete = mutation "session.recovery.delete" {
            mutating: true,
            params: SessionTargetRequest,
            result: EmptyPayload,
            refusals: [SessionNotFound, SessionRecoveryRefused, PlanHandOffUnfinished],
        },
        /// Searches every session.
        SessionSearch = query "session.search" {
            mutating: false,
            params: SessionSearchRequest,
            result: SessionSearchResponse,
            refusals: [SessionSearchCursorUnresolvable],
        },
        /// Lists matching files and folders for a session or a new project draft.
        SessionFileSearch = query "session.file.search" {
            mutating: false,
            params: SessionFileSearchRequest,
            result: SessionFileSearchResponse,
            refusals: [
                SessionNotFound,
                SessionWorkingFolderMissing,
                RepoMountNotFound,
                RepoMountRootResolutionFailed,
                RepoMountOutsideTrustEnvelope,
                WorkspaceRootUnavailable,
            ],
        },
        /// Reads the files a conversion did not copy, page by page.
        SessionConversionSkippedFileList = query "session.conversion.skippedFile.list" {
            mutating: false,
            params: SessionConversionSkippedFileListRequest,
            result: SessionConversionSkippedFileListResponse,
            refusals: [SessionNotFound],
        },
    ];
}

/// The module's TypeScript face.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "session/methods",
    doc: "Session reads, stream frames, actions, searches and conversion reports.",
    definitions: &[
        Definition::read::<SessionState>(),
        Definition::read::<SessionShape>(),
        Definition::read::<SessionAddress>(),
        Definition::read::<SessionRecord>(),
        Definition::read::<SessionReadRequest>(),
        Definition::read::<SessionExistsResponse>().checked(),
        Definition::read::<SessionLiveRun>(),
        Definition::read::<SessionStandingEvent>(),
        Definition::read::<SessionReadResponse>(),
        Definition::read::<SessionEventSubscribeRequest>(),
        Definition::read::<SessionStreamPiece>(),
        Definition::read::<SessionStreamEndedRow>(),
        Definition::read::<SessionStreamChange>(),
        Definition::read::<SessionStreamFrame>().checked(),
        Definition::read::<SessionTargetRequest>(),
        Definition::read::<SessionRenameRequest>(),
        Definition::read::<SessionRenameResponse>(),
        Definition::read::<SessionSearchCursor>(),
        Definition::read::<SessionSearchRequest>(),
        Definition::read::<SearchMatchRange>(),
        Definition::read::<SessionSearchHit>(),
        Definition::read::<SessionSearchGroup>(),
        Definition::read::<SessionSearchResponse>(),
        Definition::read::<SessionFileSearchRequest>(),
        Definition::read::<SessionFileSearchEntryKind>(),
        Definition::read::<SessionFileSearchEntry>(),
        Definition::read::<SessionFileSearchResponse>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&SESSION_METHOD_DESCRIPTORS],
};
