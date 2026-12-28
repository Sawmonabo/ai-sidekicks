//! A session's notices and flow rows: the rows its controls write, the notices about its provider
//! (its build, its restarts, its warnings, its ignored settings, a level that cannot run here), the
//! moves of its level and mode, the notices about the WSL 2 distribution it runs in, the rebuild of
//! its worktree folder, the turning on and off of voice, the flag from a provider's own reviewer,
//! the live frame of a provider's safety hold on a turn, and the changes to its level and rules its
//! process has yet to take.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::definition::AgentId;
use crate::agent::definition::binding::ProviderToken;
use crate::approval::{ApprovalCategory, RememberedScope};
use crate::command::ExitCode;
use crate::error::ERROR_MESSAGE_MAX_LEN;
use crate::free_form_string::FilesystemPath;
use crate::git::hosting::ChangeRequestIdentity;
use crate::git::shared::GitRefName;
use crate::machine::settings::VoiceMode;
use crate::place::{DistroName, Place};
use crate::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use crate::provider::driver::methods::{PROVIDER_WIRE_HANDLE_MAX_LEN, PROVIDER_WIRE_TOKEN_MAX_LEN};
use crate::provider::driver::output_speed::ProviderOutputSpeedLevel;
use crate::provider::id::ProviderId;
use crate::provider::settings::ProviderVersion;
use crate::release_manifest::Sha256Hex;
use crate::run::id::RunId;
use crate::session::controls::methods::{
    PermissionLevel, SessionMode, SessionReviewTarget, SideQuestionId, SideQuestionText,
};
use crate::session::cost::{TokensPerRun, UsdMicros};
use crate::session::id::SessionId;
use crate::turn::ProviderTurnId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::voice::VoiceKind;
use crate::wire::True;
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::text::{ComposedText, FreeFormText, NonEmptyText};
use crate::wire::{Never, literal};

pub mod usage;

/// The `session.sideQuestion.answered` payload: the person's question and the provider's answer,
/// each as written. The aside never enters the conversation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionSideQuestionAnsweredPayload {
    /// The session.
    pub session_id: SessionId,
    /// The side question.
    pub side_question_id: SideQuestionId,
    /// The question, as written.
    pub question: SideQuestionText,
    /// The provider's answer, as written.
    pub answer: FreeFormText<{ usize::MAX }>,
}

/// The `agent.run.stepLimit.reached` payload: a turn reached the step bound and ended there, and
/// the run then ends as interrupted. `count` is the bound reached, drawn beside `Continue`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentRunStepLimitReachedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The run.
    pub run_id: RunId,
    /// The version at the crossing, which guards Continue against a later interruption.
    pub run_version: SafeInt<0>,
    /// The bound reached.
    pub count: SafeInt<1>,
}

/// The `session.spendLimit.reached` payload: the session's spend passed its `Spend limit`, so
/// every running turn in it stopped. `spendLimitUsdMicros` is the limit, drawn beside `Raise
/// limit`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionSpendLimitReachedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The limit passed.
    pub spend_limit_usd_micros: UsdMicros,
}

/// The `agent.run.tokenLimit.reached` payload: the run passed its `Tokens per run` and ended, and
/// the next message starts a new run. `tokenLimit` is the limit, drawn beside `Raise limit`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentRunTokenLimitReachedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The run.
    pub run_id: RunId,
    /// The limit passed.
    pub token_limit: TokensPerRun,
}

/// A provider's safety hold on a turn (`active`) or its release, with the faster model the
/// provider names, as sent. Relayed live on the run's state stream and never kept, so a re-opened
/// session does not show it again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunSafetyBufferingUpdatedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The run.
    pub run_id: RunId,
    /// The provider's turn id.
    pub turn_id: ProviderTurnId,
    /// Whether the hold is on.
    pub active: bool,
    /// The faster model the provider names, where it names one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>")]
    pub faster_model: Option<FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>>,
}

literal! {
    /// The `settingsIgnored` notice kind.
    pub enum SettingsIgnoredKind = "settingsIgnored";
}

/// A provider started without part of its own settings, by a report naming a file and a line in
/// it, both always; quoted from the provider's report, never composed, and posted at each start
/// that still finds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct SettingsIgnoredAtLineNotice {
    /// The session.
    pub session_id: SessionId,
    /// Always `settingsIgnored`.
    pub kind: SettingsIgnoredKind,
    /// The provider whose settings were ignored.
    pub provider: ProviderId,
    /// The agent whose provider process reported it, in whose transcript it is drawn.
    pub agent_id: AgentId,
    /// The settings file.
    pub file: FilesystemPath,
    /// The line in it.
    pub line: SafeInt<1>,
    /// Never present: a report naming a line names no key.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Never")]
    pub key: Option<Never>,
    /// The provider's own words for what it ignored, quoted from its report, where it gave any.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
    pub text: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

/// A provider started without part of its own settings, by a report naming a file and the key with
/// the bad value, each where known and never a line, or neither, where its own words alone say
/// what it ignored; quoted from the provider's report, and posted at each start that still finds
/// it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct SettingsIgnoredAtKeyNotice {
    /// The session.
    pub session_id: SessionId,
    /// Always `settingsIgnored`.
    pub kind: SettingsIgnoredKind,
    /// The provider whose settings were ignored.
    pub provider: ProviderId,
    /// The agent whose provider process reported it, in whose transcript it is drawn.
    pub agent_id: AgentId,
    /// The settings file, where one is known.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FilesystemPath")]
    pub file: Option<FilesystemPath>,
    /// The key with the bad value, where one is known.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ComposedText")]
    pub key: Option<ComposedText>,
    /// Never present: a report naming a key names no line.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Never")]
    pub line: Option<Never>,
    /// The provider's own words for what it ignored, quoted from its report, where it gave any.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
    pub text: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

/// Which kind of notice a provider warning came from: a warning, a deprecation notice, or the
/// provider's refusal to continue the session's conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ProviderWarningSource {
    /// A warning.
    Warning,
    /// A deprecation notice.
    Deprecation,
    /// A refusal to continue the session's conversation.
    Refusal,
}

/// The operation Git would report in the repository's main checkout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum MainCheckoutOperation {
    /// A merge.
    Merge,
    /// A rebase.
    Rebase,
    /// A bisect.
    Bisect,
    /// A cherry-pick.
    CherryPick,
    /// A revert.
    Revert,
}

/// Every `session.notice.posted` kind but `settingsIgnored`. A
/// crash loop names exactly one of the exit code and the signal its process ended on, and the
/// failure of its last restart where no ending was read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[schemars(inline)]
#[garde(allow_unvalidated)]
#[garde(custom(|notice: &Self, (): &()| notice.names_one_crash_loop_cause()))]
pub enum SessionNotice {
    /// A grouped update to a watched pull request or merge request.
    RequestUpdated {
        /// The session watching the request.
        session_id: SessionId,
        /// Opens this exact request even after a branch change.
        #[garde(dive)]
        request: ChangeRequestIdentity,
        /// The host-specific label and change counts, with no external discussion text.
        summary: NonEmptyText,
    },
    /// A billed permission check may be missing from the session's receipt. No count
    /// or price is available. Only the Cost section shows this notice.
    UnpricedPermissionChecks {
        /// The session in which the checks ran.
        session_id: SessionId,
    },
    /// The operating system reported a memory stop for one command's process tree.
    ToolMemoryCapReached {
        /// The session running the tool.
        session_id: SessionId,
        /// The command as launched.
        command: NonEmptyText,
        /// The limit in effect when this command started.
        cap_bytes: SafeInt<1>,
    },
    /// The system running this tool could not apply the configured memory limit.
    ToolMemoryCapUnavailable {
        /// The session running the tool.
        session_id: SessionId,
        /// The command as launched.
        command: NonEmptyText,
        /// The requested limit.
        cap_bytes: SafeInt<1>,
    },
    /// A workflow control in the composer succeeded.
    WorkflowCommand {
        /// The session.
        session_id: SessionId,
        /// The confirmation of the change.
        message: NonEmptyText,
    },
    /// The conversation was reopened to take new definitions.
    ConversationReloaded {
        /// The session.
        session_id: SessionId,
    },
    /// A review started.
    ReviewStarted {
        /// The session.
        session_id: SessionId,
        /// What the review covers.
        target: SessionReviewTarget,
    },
    /// A review finished.
    ReviewFinished {
        /// The session.
        session_id: SessionId,
    },
    /// The session was prepared for voice, without opening a microphone.
    VoiceStarted {
        /// The session.
        session_id: SessionId,
        /// The operation this session is ready for.
        voice_kind: VoiceKind,
        /// How the person speaks: held while talking, or tapped to start and stop.
        mode: VoiceMode,
    },
    /// Voice was turned off in the session.
    VoiceEnded {
        /// The session.
        session_id: SessionId,
    },
    /// The provider's answer to an explicit goal read. This changes no goal.
    GoalRead {
        /// The session.
        session_id: SessionId,
        /// The agent whose conversation answered.
        agent_id: AgentId,
        /// The provider's current status and objective, or its report of no goal.
        output: FreeFormText<{ usize::MAX }>,
    },
    /// The provider ended the turn at its cap on unmet goal checks; the goal stays active.
    GoalNotMet {
        /// The session.
        session_id: SessionId,
        /// The agent whose goal it is.
        agent_id: AgentId,
    },
    /// A goal check ran past its limit; the goal stays active.
    GoalCheckUnfinished {
        /// The session.
        session_id: SessionId,
        /// The agent whose goal it is.
        agent_id: AgentId,
    },
    /// A warning, a deprecation notice or a refusal to continue the conversation from the
    /// provider, in its own words where it gave any.
    ProviderWarning {
        /// The session.
        session_id: SessionId,
        /// Which kind of notice it came from.
        source: ProviderWarningSource,
        /// The warning or the driver's explanation, absent on a refusal without words.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
        text: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
        /// The provider's details, where it sent any.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
        details: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    },
    /// A real protection failed, such as a provider reporting Sandboxed without an available
    /// sandbox. A temporary move from Reviewed to Ask or Read-only uses `LevelMoved` only.
    LevelUnavailable {
        /// The session.
        session_id: SessionId,
        /// The provider that reported the level unavailable.
        provider: ProviderId,
        /// The level that cannot run.
        level: PermissionLevel,
    },
    /// The session's level or mode moved, by the person or by a mode its provider reported; it
    /// carries both as they now stand, so every client's controls read one source, and draws no
    /// row.
    LevelMoved {
        /// The session.
        session_id: SessionId,
        /// The level it runs at.
        level: PermissionLevel,
        /// Whether its next turns plan or build.
        session_mode: SessionMode,
    },
    /// The session resumed on a new build. This records the actual move for audit.
    ProviderUpdated {
        /// The session.
        session_id: SessionId,
        /// The provider.
        provider: ProviderId,
        /// The version it left.
        from_version: ProviderVersion,
        /// The version it runs.
        to_version: ProviderVersion,
    },
    /// A provider process a crash ended the session's turn on, or its crash loop stopped, runs
    /// again, brought back by the daemon's own restart, the next send's start or the person's
    /// restart; drawn as a row.
    ProviderRestarted {
        /// The session.
        session_id: SessionId,
        /// The provider.
        provider: ProviderId,
    },
    /// The provider process ended too many times in a short window and the daemon stopped
    /// restarting it, with the exit code or the signal it ended on, the seconds it answered
    /// nothing before the daemon ended it, or, where the daemon read no ending, the failure its
    /// last restart gave, else that its last end could not be read, exactly one of them; drawn
    /// as a row, and the next send starts it again.
    #[schemars(extend("oneOf" = [
        { "required": ["exitCode"], "properties": { "exitCode": true } },
        { "required": ["signal"], "properties": { "signal": true } },
        { "required": ["silentSeconds"], "properties": { "silentSeconds": true } },
        { "required": ["startFailure"], "properties": { "startFailure": true } },
        { "required": ["isEndUnread"], "properties": { "isEndUnread": { "const": true } } },
    ]))]
    ProviderCrashLoop {
        /// The session.
        session_id: SessionId,
        /// The provider.
        provider: ProviderId,
        /// The exit code it ended with, where it ended with one.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ExitCode")]
        exit_code: Option<ExitCode>,
        /// The signal it ended on, where it ended on one.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>")]
        signal: Option<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>>,
        /// How long it answered nothing before the daemon ended it, in seconds, where that ended
        /// it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SafeInt<1>")]
        silent_seconds: Option<SafeInt<1>>,
        /// The failure its last restart gave, word for word, where no ending was read.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
        start_failure: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
        /// `true` where no wait could read how its last process ended and no restart failed, so
        /// no other cause is known; absent otherwise.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "bool")]
        is_end_unread: Option<bool>,
    },
    /// An automatic model switch accepted by the provider.
    UsageModelSwitched {
        /// The session that changed.
        session_id: SessionId,
        /// The visible receipt. It has no actions of its own.
        switched: usage::UsageModelSwitch,
    },
    /// The current remedy and the destination to restore when ordinary usage returns.
    UsageNoticeChanged {
        /// The session that owns both the card and its retained model.
        session_id: SessionId,
        /// The latest notice state, including an unfinished settings update.
        notice: Box<usage::UsageNotice>,
        /// A fork preserves prior receipts but takes no action on a copied notice.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "True")]
        inherited_from_parent: Option<True>,
    },
    /// The person's answer settles one suggestion, independently of later usage notices.
    LowerCreditModelAnswered {
        /// The session in which the person answered.
        session_id: SessionId,
        /// The offer this answer belongs to.
        source_digest: Sha256Hex,
        /// The accepted choice. A switch requires a provider confirmation.
        choice: usage::LowerCreditChoice,
    },
    /// A lower-cost model the provider offered after the lead's turn ended.
    LowerCreditModelOffered {
        /// The session receiving the suggestion.
        session_id: SessionId,
        /// The lead run whose turn ended.
        run_id: RunId,
        /// The provider's target model.
        model_id: ProviderToken,
        /// The name in the provider's model list.
        display_name: ProviderToken,
        /// The target model's default reasoning effort.
        default_effort: ProviderToken,
        /// Identifies the original lead revision and payer without disclosing account details.
        source_digest: Sha256Hex,
        /// A fork preserves this row only as history. Its lead can receive its own offer.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "True")]
        inherited_from_parent: Option<True>,
    },
    /// The provider declared a different speed from the one requested for this run.
    OutputSpeedUnavailable {
        /// The session.
        session_id: SessionId,
        /// The run whose speed changed.
        run_id: RunId,
        /// The requested level.
        requested: ProviderOutputSpeedLevel,
        /// The provider's actual reading, including an unrecognized state.
        declared: ProviderOutputSpeedLevel,
        /// The provider's reason, where it sent one.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
        reason: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    },
    /// The person's own prompt hook blocked words the app steered into the run's turn for the
    /// person, never sent as a message of theirs: the note when they moved its helpers to the
    /// background, or the words their declined approval is followed by; with the hook's own
    /// answer, drawn as one line at the end of the turn that took them.
    SteeredWordsBlocked {
        /// The session.
        session_id: SessionId,
        /// The run whose turn took the steered words.
        run_id: RunId,
        /// The hook's own answer, as the provider reports it, where it gave one.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
        words: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    },
    /// The session's provider is not installed where the session runs, so no provider process
    /// started; `place` names where, present on a Windows computer with a WSL 2 distribution.
    ProviderMissing {
        /// The session.
        session_id: SessionId,
        /// The provider.
        provider: ProviderId,
        /// Where the session runs.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Place")]
        place: Option<Place>,
    },
    /// The WSL 2 distribution the session runs in is no longer on this computer, so the session
    /// cannot run.
    DistributionRemoved {
        /// The session.
        session_id: SessionId,
        /// The distribution.
        distro: DistroName,
    },
    /// The session, which runs in a WSL 2 distribution, cannot run while WSL does not answer; the
    /// daemon tries WSL again after each wake and once an hour.
    WslNotAnswering {
        /// The session.
        session_id: SessionId,
    },
    /// The WSL 2 distribution the session runs in stopped and could not start again, with the
    /// error the last start gave, word for word, where it gave one.
    DistributionRestartFailed {
        /// The session.
        session_id: SessionId,
        /// The distribution.
        distro: DistroName,
        /// The error the last start gave; absent where it printed nothing before its deadline.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<ERROR_MESSAGE_MAX_LEN>")]
        error: Option<FreeFormText<ERROR_MESSAGE_MAX_LEN>>,
    },
    /// A project moved without its undo history. New captures start at its destination.
    CapturesLeftBehind {
        /// The affected session.
        session_id: SessionId,
        /// The old project folder whose captures remain in place.
        path: FilesystemPath,
    },
    /// A run's setup rebuilt the session's own worktree folder, deleted outside the app, from its
    /// branch at the same place before the run started; drawn as one quiet row at the message that
    /// started the run.
    WorktreeRebuilt {
        /// The session.
        session_id: SessionId,
        /// The branch the tree was rebuilt from.
        branch: GitRefName,
    },
    /// An operation appeared in the main checkout during a sandboxed worktree command.
    MainCheckoutOperationAppeared {
        /// The session running the command.
        session_id: SessionId,
        /// The run whose command was in progress.
        run_id: RunId,
        /// What appeared, regardless of who started it.
        operation: MainCheckoutOperation,
    },
    /// A browser call of the session needed the headless browser and the service is fetching
    /// Chrome for Testing's headless shell once before the call goes on; drawn as one flow row.
    ChromiumFetching {
        /// The session whose call needed the browser.
        session_id: SessionId,
        /// The version being fetched.
        version: NonEmptyText,
    },
}

impl SessionNotice {
    /// Holds a crash loop to exactly one cause: the exit code or the signal its process ended on,
    /// the silence the daemon ended it for, its last restart's failure, or its last end unread,
    /// which only `true` names; every other kind names none.
    fn names_one_crash_loop_cause(&self) -> garde::Result {
        match self {
            Self::ProviderCrashLoop {
                exit_code,
                signal,
                silent_seconds,
                start_failure,
                is_end_unread,
                ..
            } => {
                let named = [
                    exit_code.is_some(),
                    signal.is_some(),
                    silent_seconds.is_some(),
                    start_failure.is_some(),
                    is_end_unread.is_some(),
                ];
                if *is_end_unread == Some(false) {
                    Err(garde::Error::new(
                        "a crash loop's isEndUnread is only ever true",
                    ))
                } else if named.iter().filter(|is_named| **is_named).count() == 1 {
                    Ok(())
                } else {
                    Err(garde::Error::new(concat!(
                        "a crash loop names exactly one of exitCode, signal, silentSeconds, ",
                        "startFailure and isEndUnread"
                    )))
                }
            }
            Self::RequestUpdated { .. }
            | Self::UnpricedPermissionChecks { .. }
            | Self::ToolMemoryCapReached { .. }
            | Self::ToolMemoryCapUnavailable { .. }
            | Self::WorkflowCommand { .. }
            | Self::ConversationReloaded { .. }
            | Self::ReviewStarted { .. }
            | Self::ReviewFinished { .. }
            | Self::VoiceStarted { .. }
            | Self::VoiceEnded { .. }
            | Self::GoalRead { .. }
            | Self::GoalNotMet { .. }
            | Self::GoalCheckUnfinished { .. }
            | Self::ProviderWarning { .. }
            | Self::LevelUnavailable { .. }
            | Self::LevelMoved { .. }
            | Self::ProviderUpdated { .. }
            | Self::ProviderRestarted { .. }
            | Self::UsageModelSwitched { .. }
            | Self::UsageNoticeChanged { .. }
            | Self::LowerCreditModelAnswered { .. }
            | Self::LowerCreditModelOffered { .. }
            | Self::OutputSpeedUnavailable { .. }
            | Self::SteeredWordsBlocked { .. }
            | Self::ProviderMissing { .. }
            | Self::DistributionRemoved { .. }
            | Self::WslNotAnswering { .. }
            | Self::DistributionRestartFailed { .. }
            | Self::CapturesLeftBehind { .. }
            | Self::WorktreeRebuilt { .. }
            | Self::MainCheckoutOperationAppeared { .. }
            | Self::ChromiumFetching { .. } => Ok(()),
        }
    }
}

/// The `session.notice.posted` payload. A `settingsIgnored` report names a file and either a line
/// or a key, each where known.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
#[garde(allow_unvalidated)]
pub enum SessionNoticePostedPayload {
    /// A provider ignored part of its settings, by a report naming a file and a line.
    SettingsIgnoredAtLine(SettingsIgnoredAtLineNotice),
    /// A provider ignored part of its settings, by a report naming a file and a key where known.
    SettingsIgnoredAtKey(SettingsIgnoredAtKeyNotice),
    /// Every other notice.
    Notice(#[garde(dive)] SessionNotice),
}

/// Which of a provider's reviewer signals a flag carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ModerationReviewSignal {
    /// A warning.
    ReviewWarning,
    /// A required review.
    ReviewRequired,
}

/// The `approval.reviewer.flagged` payload: a warning or a required review from the provider's own
/// reviewer, drawn as one row in the provider's words. `eventId` names the item the flag is about;
/// `text` is the words the row shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApprovalReviewerFlaggedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The run.
    pub run_id: RunId,
    /// The agent.
    pub agent_id: AgentId,
    /// The item the flag is about.
    pub event_id: ComposedText,
    /// Which signal it carries.
    pub signal: ModerationReviewSignal,
    /// The words the row shows.
    pub text: FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
}

/// A change to the session's level or rules its provider process has not taken: the process holds
/// a value from its launch that the change took away, so the change applies when the process is
/// relaunched at its next moment with no turn and no background work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum SessionWaitingChange {
    /// The session's level moved.
    LevelMoved {
        /// When the move landed.
        #[garde(dive)]
        since: WireInstant,
    },
    /// One of the session's rules was revoked.
    RuleRevoked {
        /// What the rule was about, as the rule list carries it.
        category: ApprovalCategory,
        /// The rule's reach, words and sense, as the rule list carries them.
        scope: RememberedScope,
        /// When the revoke landed.
        #[garde(dive)]
        since: WireInstant,
    },
}

/// The `session.waitingChanges.changed` payload: the changes the session's process has not taken,
/// as `session.read`'s `waitingChanges` reads them after the change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionWaitingChangesChangedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The changes waiting now, empty when none does.
    #[garde(dive)]
    pub waiting_changes: Vec<SessionWaitingChange>,
}

/// What writes in a folder the person's own provider settings add to a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionAddedFolderReach {
    /// A working folder of the session: its file tools and its commands write there.
    FilesAndCommands,
    /// A folder only the session's sandboxed commands write; its file tools are refused there.
    CommandsOnly,
}

/// A folder outside the session's worktree that the person's own provider settings, or their
/// administrator's, let the session write, as the provider reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionAddedFolder {
    /// The folder, as the settings write it.
    pub path: FilesystemPath,
    /// What writes there.
    pub reach: SessionAddedFolderReach,
}

/// The `session.addedFolders.changed` payload: the folders the person's own provider settings add
/// to the session, as `session.read`'s `addedFolders` reads them after the change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionAddedFoldersChangedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The folders added now, empty when none is.
    pub added_folders: Vec<SessionAddedFolder>,
}

/// The module's TypeScript face.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "session/controls/events",
    doc: "A session's notices and flow rows: the rows its controls write, the notices about its \
          provider and about the WSL 2 distribution it runs in, the rebuild of its worktree \
          folder, the flag from a provider's own reviewer, the live frame of a provider's safety \
          hold on a turn, the changes to its level and rules its process has yet to take, and the \
          folders the person's own provider settings add to it.",
    definitions: &[
        Definition::read::<SessionSideQuestionAnsweredPayload>(),
        Definition::read::<AgentRunStepLimitReachedPayload>(),
        Definition::read::<SessionSpendLimitReachedPayload>(),
        Definition::read::<AgentRunTokenLimitReachedPayload>(),
        Definition::read::<RunSafetyBufferingUpdatedPayload>(),
        Definition::read::<ProviderWarningSource>(),
        Definition::read::<MainCheckoutOperation>(),
        Definition::read::<usage::LowerCreditChoice>(),
        Definition::read::<usage::UsageLimitTarget>(),
        Definition::read::<usage::UsageLimitAction>(),
        Definition::read::<usage::UsageNotice>(),
        Definition::read::<usage::UsageRoute>(),
        Definition::read::<usage::UsagePhase>(),
        Definition::read::<usage::UsageModelSwitch>(),
        Definition::read::<usage::UsageLimitCard>(),
        Definition::read::<SessionNoticePostedPayload>(),
        Definition::read::<ModerationReviewSignal>(),
        Definition::read::<ApprovalReviewerFlaggedPayload>(),
        Definition::read::<SessionWaitingChange>(),
        Definition::read::<SessionWaitingChangesChangedPayload>(),
        Definition::read::<SessionAddedFolderReach>(),
        Definition::read::<SessionAddedFolder>(),
        Definition::read::<SessionAddedFoldersChangedPayload>(),
    ],
    constants: &[],
    method_tables: &[],
};
