//! `transcript.search`: one session's own search over every row it holds, loaded on screen or not.
//! The find box's `N of M` speaks for the whole session, and stepping to a match in unloaded
//! history loads that history then. The count and each hit's position come from the daemon.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use unicode_normalization::char::canonical_combining_class;
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

use crate::event::registry::SessionEventType;
use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::jsonrpc::page::{PAGE_MAX_BYTES, fits_one_page};
use crate::provider::driver::declared_loss::DeclaredLossKind;
use crate::session::event_cursor::EventCursor;
use crate::session::id::SessionId;
use crate::session::methods::{SearchMatchRange, require_match_ranges_in_order_within};
use crate::transcript::limits::{TRANSCRIPT_READ_LIMIT_MAX, TRANSCRIPT_SEARCH_TEXT_MAX_LEN};
use crate::transcript::operations::TranscriptReadLimit;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;
use crate::wire::text::{BoundedText, FreeFormText};
use crate::wire::{False, True};

/// Whether `character` is a nonspacing mark that is a diacritic or spells nothing: an accent of
/// Latin, Greek or Cyrillic set on its letter (combining classes 200 and up), a Hebrew point or an
/// Arabic vowel mark (10 to 35), or an invisible joiner or variation selector. A mark that spells a
/// sound, an Indic vowel sign or virama, a Thai or Tibetan vowel, or the kana voicing mark, stays:
/// dropped, it would merge different words.
pub fn is_dropped_mark(character: char) -> bool {
    character.general_category() == GeneralCategory::NonspacingMark
        && (matches!(canonical_combining_class(character), 10..=35 | 200..)
            || matches!(
                character,
                '\u{34F}' | '\u{180B}'..='\u{180D}' | '\u{180F}' | '\u{FE00}'..='\u{FE0F}'
                    | '\u{E0100}'..='\u{E01EF}'
            ))
}

ts_constants! {
    /// The nonspacing marks omitted by Find, by code point. JavaScript has no combining class API.
    DROPPED_SEARCH_MARKS = ('\0'..=char::MAX)
        .filter(|&character| is_dropped_mark(character))
        .map(u32::from)
        .collect::<Vec<_>>();
    /// Persisted rows searched by the session index, including folded and unloaded messages.
    pub const TRANSCRIPT_SEARCH_EVENTS: &[SessionEventType] = &[
        SessionEventType::UserMessageSent,
        SessionEventType::AgentMessageSent,
        SessionEventType::AgentToolCallInvoked,
        SessionEventType::SessionToolUpdated,
        SessionEventType::AgentToolCallCompleted,
        SessionEventType::AgentToolCallFailed,
        SessionEventType::AgentCommandEnded,
        SessionEventType::AgentThinkingUpdated,
        SessionEventType::SessionCreated,
        SessionEventType::AgentProviderBindingChanged,
        SessionEventType::AgentProviderBindingChangeFailed,
        SessionEventType::SessionContextCompacted,
        SessionEventType::SessionRestoreCompleted,
        SessionEventType::AgentRunStepLimitReached,
        SessionEventType::SessionSpendLimitReached,
        SessionEventType::SessionExchangeEnded,
        SessionEventType::AgentTurnInterrupted,
        SessionEventType::AgentChildrenStopped,
        SessionEventType::AgentRunTokenLimitReached,
        SessionEventType::SessionNoticePosted,
        SessionEventType::GitSettled,
        SessionEventType::SessionSideQuestionAnswered,
        SessionEventType::SessionGoalUpdated,
        SessionEventType::SessionGoalCleared,
        SessionEventType::ApprovalReviewerFlagged,
        SessionEventType::AgentTurnRerouted,
        SessionEventType::AgentRunRecoveryStepsAdded,
        SessionEventType::AgentRunFailed,
        SessionEventType::WorktreeBound,
        SessionEventType::WorkspacePrepared,
        SessionEventType::WorktreeRetired,
        SessionEventType::SessionSweptToCheckout,
        SessionEventType::SessionConverted,
    ];
    /// The chat's conversion receipt, followed by its copy counts.
    pub const CONVERTED_TO_PROJECT_LABEL: &str = "Converted to project";
    /// The words queued for the next provider input after a conversion left files behind.
    pub const CONVERSION_NOTE_LABEL: &str = "Note to the sidekick";
    /// The interruption labels used by the conversation and its search.
    pub const TURN_INTERRUPTED_LABEL: &str = "Turn interrupted";
    /// How an interruption names one running child after the count.
    pub const RUNNING_CHILD_LABEL: &str = "sidekick still running";
    /// How an interruption names several running children after the count.
    pub const RUNNING_CHILDREN_LABEL: &str = "sidekicks still running";
    /// The label for a stop that ended child runs.
    pub const CHILDREN_STOPPED_LABEL: &str = "Sidekicks stopped";
    /// The label for a stop that left resumable child runs.
    pub const CHILDREN_INTERRUPTED_LABEL: &str = "Sidekicks interrupted";
    /// Process signals in the words shown by the conversation and its search.
    pub const PROCESS_SIGNAL_WORDS: &[(&str, &str)] = &[
        ("SIGKILL", "killed by the system"),
        ("SIGTERM", "told to stop"),
        ("SIGINT", "interrupted"),
        ("SIGHUP", "its terminal closed"),
        ("SIGQUIT", "told to quit"),
        ("SIGABRT", "stopped on an internal error"),
        ("SIGSEGV", "crashed on a memory error"),
        ("SIGBUS", "crashed on a memory error"),
        ("SIGILL", "crashed on an invalid instruction"),
        ("SIGFPE", "crashed on an arithmetic error"),
        ("SIGPIPE", "its output was closed"),
        ("SIGXCPU", "ran past its processor time limit"),
        ("SIGXFSZ", "ran past its file size limit"),
    ];
    /// The explanation when the signal has no more specific display name.
    pub const UNNAMED_PROCESS_SIGNAL: &str = "stopped by a system signal";
    /// The notice a protected operation leaves in the main checkout.
    pub const MAIN_CHECKOUT_OPERATION_LABEL: &str = "started in main checkout · Left as it is";
    /// The start of a successful switch.
    pub const SWITCHED_TO_LABEL: &str = "Switched to";
    /// The start of a successful current-account change.
    pub const ACCOUNT_SWITCH_LABEL: &str = "Switched all sessions to";
    /// How the destination picked up the conversation.
    pub const SWITCH_BRIEF_LABEL: &str = "continued from a brief";
    /// The words after the count of one loss.
    pub const SWITCH_LOSS_LABEL: &str = "thing did not carry over";
    /// The words after a count of several losses.
    pub const SWITCH_LOSSES_LABEL: &str = "things did not carry over";
    /// The start of a failed switch.
    pub const SWITCH_TO_LABEL: &str = "Switch to";
    /// The word after a failed switch's destination.
    pub const SWITCH_FAILED_LABEL: &str = "failed";
    /// A change of effort on the same model.
    pub const EFFORT_CHANGED_LABEL: &str = "Effort changed";
    /// A change of output speed on the same model.
    pub const OUTPUT_SPEED_CHANGED_LABEL: &str = "Output speed changed";
    /// A change of model options, whose contents stay out of the transcript.
    pub const MODEL_OPTIONS_CHANGED_LABEL: &str = "Model options changed";
    /// The destination of a switch to the model's own context window.
    pub const DEFAULT_CONTEXT_LABEL: &str = "default context";
    /// A switch destination with no account name to show.
    pub const SWITCH_OTHER_ACCOUNT_LABEL: &str = "another account";
    /// A switch destination whose account is no longer registered.
    pub const SWITCH_REMOVED_ACCOUNT_LABEL: &str = "Removed account";
    /// The expanded list of what a hand-over could not carry.
    pub const SWITCH_LOSS_WORDS: &[(DeclaredLossKind, &str)] = &[
        (DeclaredLossKind::ProviderPrivateReasoning, "Private reasoning"),
        (DeclaredLossKind::ContextTruncated, "Older exchanges"),
        (DeclaredLossKind::ToolCallHistoryRepaired, "Incomplete tool calls"),
        (DeclaredLossKind::ConversationHistorySummarized, "Earlier exchanges word for word"),
        (DeclaredLossKind::HelperConversations, "Sidekick conversations"),
        (DeclaredLossKind::ToolOutputBodies, "Full tool output"),
        (DeclaredLossKind::LiveToolCalls, "Tool calls in progress"),
        (DeclaredLossKind::ProviderSkillAndCommandNames, "Provider skills and commands"),
        (DeclaredLossKind::TurnContentUnavailable, "Unavailable turn content"),
    ];
    /// The reason a switch failed, with the account's specific state where known.
    pub const SWITCH_FAILURE_WORDS: &[(&str, &str)] = &[
        ("providerUnavailable", "provider unavailable"),
        ("modelUnavailable", "model unavailable"),
        ("accountUnavailable", "account unavailable"),
        ("outputSpeedUnavailable", "output speed unavailable"),
        ("interruptRefused", "could not interrupt the current turn"),
        ("targetUnstartable", "could not start the new conversation"),
        ("reauthRequired", "login expired"),
        ("homeMissing", "account folder missing"),
        ("indeterminate", "could not check the login"),
        ("notRegistered", "account no longer registered"),
    ];
    /// The compaction line shared by the transcript and its search index.
    pub const COMPACTION_LABEL: &str = "Context compacted";
    /// The step limit line shared by the transcript and its search index.
    pub const STEP_LIMIT_LABEL: &str = "Step limit reached";
    /// The spend limit line shared by the transcript and its search index.
    pub const SPEND_LIMIT_LABEL: &str = "Spend limit reached";
    /// The spend interruption line shared by the transcript and its search index.
    pub const SPEND_INTERRUPTION_LABEL: &str = "Stopped at the spend limit";
    /// The token limit line shared by the transcript and its search index.
    pub const TOKEN_LIMIT_LABEL: &str = "Token limit reached";
    /// The named voice actions and gestures shared by the composer, transcript and index.
    pub const VOICE_DICTATE_LABEL: &str = "Dictate";
    /// A spoken exchange.
    pub const VOICE_CALL_LABEL: &str = "Live call";
    /// Hold to speak.
    pub const VOICE_HOLD_HINT: &str = "Hold Space to talk";
    /// Tap to speak in an empty draft.
    pub const VOICE_TAP_HINT: &str = "Tap Space to talk";
    /// The voice ended line shared by the transcript and its search index.
    pub const VOICE_ENDED_LABEL: &str = "Voice ended";
    /// The side question line shared by the transcript and its search index.
    pub const SIDE_QUESTION_LABEL: &str = "Side question · not in this conversation";
    /// The goal updated line shared by the transcript and its search index.
    pub const GOAL_UPDATED_LABEL: &str = "Goal updated";
    /// The goal set line shared by the transcript and its search index.
    pub const GOAL_SET_LABEL: &str = "Goal set";
    /// The goal paused line shared by the transcript and its search index.
    pub const GOAL_PAUSED_LABEL: &str = "Goal paused";
    /// The goal blocked line shared by the transcript and its search index.
    pub const GOAL_BLOCKED_LABEL: &str = "Goal blocked";
    /// The goal budget line shared by the transcript and its search index.
    pub const GOAL_BUDGET_LABEL: &str = "Goal stopped · budget limit reached";
    /// The goal usage line shared by the transcript and its search index.
    pub const GOAL_USAGE_LABEL: &str = "Goal stopped · usage limit reached";
    /// The goal completed line shared by the transcript and its search index.
    pub const GOAL_COMPLETED_LABEL: &str = "Goal completed";
    /// The goal impossible line shared by the transcript and its search index.
    pub const GOAL_IMPOSSIBLE_LABEL: &str = "Goal impossible";
    /// The goal cleared line shared by the transcript and its search index.
    pub const GOAL_CLEARED_LABEL: &str = "Goal cleared";
    /// The goal not met line shared by the transcript and its search index.
    pub const GOAL_NOT_MET_LABEL: &str = "Goal not met · still active";
    /// The goal check unfinished line shared by the transcript and its search index.
    pub const GOAL_CHECK_UNFINISHED_LABEL: &str = "Goal check did not finish · still active";
    /// The conversation reloaded line shared by the transcript and its search index.
    pub const CONVERSATION_RELOADED_LABEL: &str = "Sidekicks reloaded";
    /// The review started line shared by the transcript and its search index.
    pub const REVIEW_STARTED_LABEL: &str = "Review started";
    /// The review finished line shared by the transcript and its search index.
    pub const REVIEW_FINISHED_LABEL: &str = "Review finished";
    /// The review warning line shared by the transcript and its search index.
    pub const REVIEW_WARNING_LABEL: &str = "Review warning";
    /// The review required line shared by the transcript and its search index.
    pub const REVIEW_REQUIRED_LABEL: &str = "Review required";
    /// The model switched line shared by the transcript and its search index.
    pub const MODEL_SWITCHED_LABEL: &str = "Model switched";
    /// The fast output unavailable line shared by the transcript and its search index.
    pub const FAST_OUTPUT_UNAVAILABLE_LABEL: &str = "Fast output is not available on this model · running at standard speed";
    /// The turn ended line shared by the transcript and its search index.
    pub const TURN_ENDED_LABEL: &str = "Turn ended";
    /// The wsl not answering line shared by the transcript and its search index.
    pub const WSL_NOT_ANSWERING_LABEL: &str = "WSL is not answering. Restarting Windows brings it back.";
    /// The provider restarted line shared by the transcript and its search index.
    pub const PROVIDER_RESTARTED_LABEL: &str = "Restarted";
    /// The provider crash loop line shared by the transcript and its search index.
    pub const PROVIDER_CRASH_LOOP_LABEL: &str = "Not restarted";
    /// The conversation and search join these labels to the recorded worktree names.
    pub const WORKTREE_LABEL: &str = "Worktree";
    /// Between the new checkout's name and the ref it started from.
    pub const CREATED_OFF_LABEL: &str = "created off";
    /// After the retired checkout's name.
    pub const REMOVED_LABEL: &str = "removed";
    /// A requested move to another checkout.
    pub const MOVED_TO_WORKTREE_LABEL: &str = "Moved to worktree";
    /// A requested move to the project's own checkout.
    pub const MOVED_TO_REPO_ROOT_LABEL: &str = "Moved to the repo root";
    /// The swept to checkout line shared by the transcript and its search index.
    pub const SWEPT_TO_CHECKOUT_LABEL: &str = "Worktree removed · Moved back to the repo root";
    /// The worktree rebuilt line shared by the transcript and its search index.
    pub const WORKTREE_REBUILT_LABEL: &str = "Worktree rebuilt from";
    /// The forked from line shared by the transcript and its search index.
    pub const FORKED_FROM_LABEL: &str = "Forked from";
    /// The captures left behind line shared by the transcript and its search index.
    pub const CAPTURES_LEFT_BEHIND_LABEL: &str = "Earlier undo points left in";
}

/// The order to walk matching rows in one session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum TranscriptSearchOrder {
    /// Continue with `afterCursor` set to the preceding page's `nextCursor`.
    OldestFirst,
    /// Continue with `beforeCursor` set to the preceding page's `nextCursor`.
    NewestFirst,
}

/// Search the rows strictly between the cursors, reaching either end when its cursor is absent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TranscriptSearchRequest {
    /// The session.
    pub session_id: SessionId,
    /// The text to find.
    pub query: FreeFormText<TRANSCRIPT_SEARCH_TEXT_MAX_LEN>,
    /// The number locale used to render the conversation's counts, absent for plain digits.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BoundedText<1, EVENT_FIELD_MAX_LEN>")]
    pub number_locale: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
    /// The order of the hits, independent of the bounds.
    pub order: TranscriptSearchOrder,
    /// Search strictly after this position.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "EventCursor")]
    pub after_cursor: Option<EventCursor>,
    /// Search strictly before this position.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "EventCursor")]
    pub before_cursor: Option<EventCursor>,
    /// The most hits to answer.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "TranscriptReadLimit")]
    pub limit: Option<TranscriptReadLimit>,
}

/// One row holding a match: where it is in the session, and the line the match sits in. Its
/// ranges run in order, never overlap, and sit inside the snippet, counted in UTF-16 units.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TranscriptSearchHit {
    /// The row.
    pub row_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// The row's position, which a `transcript.read` around it loads from.
    pub cursor: EventCursor,
    /// The line the match sits in.
    pub snippet: BoundedText<1, TRANSCRIPT_SEARCH_TEXT_MAX_LEN>,
    /// The matched stretches to mark.
    #[garde(dive)]
    #[garde(custom(|match_ranges: &BoundedVec<SearchMatchRange, 1, { usize::MAX }>, (): &()| {
        require_match_ranges_in_order_within(self.snippet.as_str(), match_ranges.as_slice())
    }))]
    pub match_ranges: BoundedVec<SearchMatchRange, 1, { usize::MAX }>,
}

/// A page's hits, `MIN` to [`TRANSCRIPT_READ_LIMIT_MAX`] of them.
pub type SearchHits<const MIN: usize> =
    BoundedVec<TranscriptSearchHit, MIN, TRANSCRIPT_READ_LIMIT_MAX>;

/// A page of hits with more after it: at least one hit, and the cursor to continue from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
#[garde(allow_unvalidated)]
pub struct TranscriptSearchContinuing {
    /// Matching rows within the bounds, across all pages.
    pub match_count: SafeInt<0>,
    /// The hits in the requested order.
    #[garde(dive)]
    #[garde(custom(|hits: &SearchHits<1>, (): &()| {
        require_hits_counted(hits.as_slice(), self.match_count)
    }))]
    #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
    pub hits: SearchHits<1>,
    /// More hits follow.
    pub has_more: True,
    /// Where to continue.
    pub next_cursor: EventCursor,
}

/// The last page of hits, possibly empty.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
#[garde(allow_unvalidated)]
pub struct TranscriptSearchTerminal {
    /// Matching rows within the bounds, across all pages.
    pub match_count: SafeInt<0>,
    /// The hits in the requested order.
    #[garde(dive)]
    #[garde(custom(|hits: &SearchHits<0>, (): &()| {
        require_hits_counted(hits.as_slice(), self.match_count)
    }))]
    #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
    pub hits: SearchHits<0>,
    /// No hits follow.
    pub has_more: False,
}

/// One page of hits and the number of matching rows within the bounds, split on `hasMore`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
pub enum TranscriptSearchResponse {
    /// More hits follow.
    Continuing(#[garde(dive)] TranscriptSearchContinuing),
    /// The last page.
    Terminal(#[garde(dive)] TranscriptSearchTerminal),
}

/// Check the frame budget and count each matching row once, however many ranges it holds.
fn require_hits_counted(hits: &[TranscriptSearchHit], match_count: SafeInt<0>) -> garde::Result {
    fits_one_page(&hits, &())?;
    if u64::try_from(hits.len()).is_ok_and(|count| count > match_count.get()) {
        return Err(garde::Error::new("matchCount must cover this page's rows"));
    }
    Ok(())
}

/// The module's TypeScript face.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "transcript/search",
    doc: "`transcript.search`: one session's own search over every row it holds, loaded on screen \
          or not.",
    definitions: &[
        Definition::read::<TranscriptSearchOrder>(),
        Definition::read::<TranscriptSearchRequest>(),
        Definition::read::<TranscriptSearchHit>(),
        Definition::read::<TranscriptSearchResponse>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
