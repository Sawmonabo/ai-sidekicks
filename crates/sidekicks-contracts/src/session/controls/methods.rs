//! A session's own controls and the reads behind its composer chips: the permission level and the
//! Build or Plan mode, the auto-compact bound, the tool servers and their resources, the live `/`
//! list, the side question, the compaction of the session's conversation, the review, the
//! definitions reload, the step bound, the spend and token limits, and the provider sessions typed
//! in a terminal.
//!
//! Every method here names the session it acts on, and every setting it changes belongs to that
//! session alone: Settings, other sessions and future sessions are untouched.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{IntoStaticStr, VariantArray};

use crate::free_form_string::FilesystemPath;
use crate::internal::branded::branded_uuid_id;
use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::mcp::server::{McpServerName, McpServerStatus};
use crate::method::KeyedRequest;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::provider::account::methods::ProviderUsageAccount;
use crate::provider::declaration::ProviderDeclarationText;
use crate::provider::driver::commands::McpConnectionOrigin;
use crate::provider::driver::compaction::SessionContextCompactResponse;
use crate::provider::id::ProviderId;
use crate::release_manifest::Sha256Hex;
use crate::run::queue::{AgentQueueItemCreateResponse, FirstSendDestination};
use crate::session::cost::{SessionBudgetState, TokensPerRun, UsdMicros};
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::id::ClientUuid;
use crate::wire::integer::SafeInt;
use crate::wire::named_scalar;
use crate::wire::number::number;
use crate::wire::text::{ComposedText, FreeFormText};

mod commands;
mod webhooks;
pub use commands::{
    SessionCommandAnswer, SessionCommandChoice, SessionMcpPromptReadRequest,
    SessionMcpPromptReadResponse, SessionProviderCommandList, SessionProviderCommandRequest,
    SessionServerPrompt,
};
pub use webhooks::{
    SESSION_WEBHOOK_EVENT_LIMIT, SessionWebhook, SessionWebhookCreateRequest,
    SessionWebhookCreateResponse, SessionWebhookEvents, SessionWebhookListResponse,
    SessionWebhookRevokeRequest,
};

/// The one input every session read takes: the session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionAddressedRequest {
    /// The session.
    pub session_id: SessionId,
}

/// A response to the specific provider occurrence shown in the session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionUsageAnswerRequest {
    /// The lead's session.
    pub session_id: SessionId,
    /// The offered action and its original identity.
    pub answer: SessionUsageAnswer,
}

/// The selected action. A client cannot pick a different destination.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SessionUsageAnswer {
    /// Answer the suggestion shown after this lead's turn.
    LowerCredit {
        /// The original lead revision and login, as recorded in the offer.
        source_digest: Sha256Hex,
        /// Which action the person pressed.
        choice: super::events::usage::LowerCreditChoice,
    },
    /// Settle the active card on the temporary model.
    Continue {
        /// The login on which the notice appeared.
        account: ProviderUsageAccount,
        /// The exact notice the person saw.
        occurrence: Sha256Hex,
    },
}

/// The acknowledgment an operation with nothing more to say answers with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionAcknowledgment {
    /// The session.
    pub session_id: SessionId,
}

/// The five permission levels, most careful first, the same five words on every provider. Only
/// the first three ever ask the person; at `sandboxed` and `yolo` the daemon answers every ask
/// itself. Plan is not a level: it is the session's mode.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
    IntoStaticStr,
    VariantArray,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum PermissionLevel {
    /// Reads only.
    Readonly,
    /// Asks before every change.
    Ask,
    /// Asks before a change a review flags.
    Reviewed,
    /// Runs inside the sandbox without asking.
    Sandboxed,
    /// Runs anything without asking.
    Yolo,
}

/// Chooses a level from the next ask. Choosing Ask while it temporarily replaces Reviewed
/// keeps Ask. Open cards stay open.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionPermissionLevelUpdateRequest {
    /// The session.
    pub session_id: SessionId,
    /// For an edited retry, require the draft's previous destination before applying the change.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FirstSendDestination")]
    pub first_send: Option<FirstSendDestination>,
    /// The level to move to.
    pub level: PermissionLevel,
}

/// The level the session now stands at.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionPermissionLevelUpdateResponse {
    /// The session.
    pub session_id: SessionId,
    /// The level it stands at.
    pub level: PermissionLevel,
}

/// Whether the session's next turns plan or build: the composer's mode control.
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
pub enum SessionMode {
    /// The turns change the work.
    Build,
    /// The turns plan without changing the work.
    Plan,
}

/// Sets the session's mode.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionModeUpdateRequest {
    /// The session.
    pub session_id: SessionId,
    /// For an edited retry, require the draft's previous destination before applying the change.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FirstSendDestination")]
    pub first_send: Option<FirstSendDestination>,
    /// The mode to run in.
    pub mode: SessionMode,
}

/// The mode the session now runs in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionModeUpdateResponse {
    /// The session.
    pub session_id: SessionId,
    /// The mode it runs in.
    pub mode: SessionMode,
}

number! {
    /// An auto-compact bound: a share of the context window, in percent, above zero and at most
    /// 100.
    AutoCompactPercent, |value| value > 0.0 && value <= 100.0, "the percent is outside (0, 100]",
    { "exclusiveMinimum": 0, "maximum": 100 }
}

/// Sets this session's own auto-compact bound from its next turn, as a percent of the window;
/// `null` returns the session to the Settings default. The accepted range comes from the provider's
/// live figures, so the daemon refuses a percent outside it; the type bounds only a percent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionAutoCompactUpdateRequest {
    /// The session.
    pub session_id: SessionId,
    /// The provider whose range the user saw.
    pub provider: ProviderId,
    /// The full model window the slider or command used to select the bound.
    pub model_window_tokens: SafeInt<1>,
    /// The bound, or `null` for the Settings default.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<AutoCompactPercent>")]
    pub percent: Option<AutoCompactPercent>,
}

/// The bound the session compacts at from its next turn, and whether it is its own.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionAutoCompactUpdateResponse {
    /// The session.
    pub session_id: SessionId,
    /// The bound.
    pub percent: AutoCompactPercent,
    /// Whether the bound is the session's own rather than the Settings default.
    pub session_override: bool,
}

/// One tool server of this session. `enabled` is whether it is on: for a session whose switch is
/// its own, its own switch, off too where every live leg reporting the server had its provider
/// switch it off; for one whose switch is the project's, the provider's own report.
/// `pendingUntilNextTurn` says a switch flipped mid-turn waits for the next turn. `reason` is the
/// failure or sign-in reason, carried for a server that is not working.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionMcpServer {
    /// The server's name.
    pub server_name: McpServerName,
    /// The server's connection state.
    pub status: McpServerStatus,
    /// Why the server is not working, where it is not.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ComposedText")]
    pub reason: Option<ComposedText>,
    /// Whether the server is on: the session's own switch, unless every live leg reporting it
    /// had its provider switch it off, or the provider's own report where the switch is the
    /// project's.
    pub enabled: bool,
    /// Whether a switch flipped mid-turn waits for the next turn.
    pub pending_until_next_turn: bool,
}

/// Whom a session's switch of a tool server reaches: the session alone, or its whole project,
/// every later session of it starting with the switch, as the session's provider keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum McpServerSwitchScope {
    /// The session alone.
    Session,
    /// The session's project.
    Project,
}

/// The session's whole server list, sent again on every change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionMcpServerList {
    /// The session.
    pub session_id: SessionId,
    /// Its servers.
    pub servers: Vec<SessionMcpServer>,
    /// Whom a switch of one of them reaches.
    pub switch_scope: McpServerSwitchScope,
    /// Whether the provider has reported the session's servers yet: `false` while a session whose
    /// list is the provider's own report has neither a live report nor a kept one, so an empty
    /// list means not yet read rather than none.
    pub has_provider_reported: bool,
}

/// Turns one server on or off: for the session alone, or for its project where the list's
/// `switchScope` says the switch is the project's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionMcpServerEnabledUpdateRequest {
    /// The session.
    pub session_id: SessionId,
    /// The server.
    pub server_name: McpServerName,
    /// Whether it is on.
    pub enabled: bool,
}

/// The switch as the session now holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionMcpServerEnabledUpdateResponse {
    /// The session.
    pub session_id: SessionId,
    /// The server.
    pub server_name: McpServerName,
    /// Whether it is on.
    pub enabled: bool,
}

/// Lists what one working server offers, for `Attach a resource…`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct McpResourceListRequest {
    /// The session.
    pub session_id: SessionId,
    /// The server.
    pub server_name: McpServerName,
}

/// One resource as the server describes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionMcpResource {
    /// The listed connection and registration. Absent when the provider reads the URI itself.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpConnectionOrigin")]
    pub origin: Option<McpConnectionOrigin>,
    /// The resource's address on its server.
    pub uri: ComposedText,
    /// The resource's name.
    pub name: ComposedText,
    /// Its title, where the server gives one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ComposedText")]
    pub title: Option<ComposedText>,
    /// Its description, where the server gives one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ComposedText")]
    pub description: Option<ComposedText>,
    /// Its media type, where the server gives one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ComposedText")]
    pub mime_type: Option<ComposedText>,
    /// Its size in bytes, where the server gives one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub size: Option<SafeInt<0>>,
}

/// The server's resources.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct McpResourceListResponse {
    /// The session.
    pub session_id: SessionId,
    /// The server.
    pub server_name: McpServerName,
    /// Its resources.
    pub resources: Vec<SessionMcpResource>,
    /// Whether every page was read; `false` where a page cap stopped the read.
    pub complete: bool,
}

branded_uuid_id! {
    /// The daemon-minted id of one side question, echoed on its answer.
    SideQuestionId
}

named_scalar! {
    /// A side question's text: a message sent into a provider turn, uncapped like any other
    /// message; not blank and free of NUL.
    SideQuestionText(FreeFormText<{ usize::MAX }>)
}

/// Asks a side question in a throwaway copy of the conversation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionSideQuestionAskRequest {
    /// The session.
    pub session_id: SessionId,
    /// The question.
    pub question: SideQuestionText,
}

/// The id the answer will carry; the answer arrives later as an event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionSideQuestionAskResponse {
    /// The session.
    pub session_id: SessionId,
    /// The side question's id.
    pub side_question_id: SideQuestionId,
}

/// Asks the provider to compact the session's conversation. At rest it compacts at once; behind a
/// running turn, or behind items already waiting on the lead's queue, it waits there as the
/// session's next item and compacts when the turn before it ends, answered `held`. The answer's
/// `refused` and `failed` arms are data a caller branches on, never a refusal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionContextCompactRequest {
    /// The session.
    pub session_id: SessionId,
    /// A call again under the same key answers the item the first held, or, while the first
    /// still compacts at rest, what it answers.
    pub client_idempotency_key: ClientUuid,
}

impl KeyedRequest for SessionContextCompactRequest {}

/// What a review covers: the working tree, the staged set, or the branch against its base.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionReviewTarget {
    /// The working tree.
    WorkingTree,
    /// The staged set.
    Staged,
    /// The branch against its base.
    Branch,
}

/// Starts the provider's own review as the session's next queued item: admitted at once on an
/// idle session, behind a running turn otherwise, and waking a session with no process as a
/// message does. Answers the queued item as a send answers it; its report lands as the agent's
/// reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionCodeReviewStartRequest {
    /// The session.
    pub session_id: SessionId,
    /// A start again under the same key answers the review the first queued.
    pub client_idempotency_key: ClientUuid,
    /// What the review covers.
    pub target: SessionReviewTarget,
}

impl KeyedRequest for SessionCodeReviewStartRequest {}

/// Sets or clears this session's own bound on how many steps one turn may take, from its next
/// turn. `null` returns the session to the machine's own value; a bound below one is refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionMaxStepsUpdateRequest {
    /// The session.
    pub session_id: SessionId,
    /// The bound, or `null` for the machine's own value.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<SafeInt<1>>")]
    pub max_steps_per_turn: Option<SafeInt<1>>,
}

/// The stored override; absent after a clear.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionMaxStepsUpdateResponse {
    /// The session.
    pub session_id: SessionId,
    /// The stored bound, absent after a clear.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub max_steps_per_turn: Option<SafeInt<1>>,
}

/// Sets or clears this session's own `Spend limit`, in micro-dollars; `null` is `Unlimited`.
/// Saving a higher limit carries on the turns the limit stopped.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionSpendLimitUpdateRequest {
    /// The session.
    pub session_id: SessionId,
    /// The limit, or `null` for `Unlimited`.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<UsdMicros>")]
    pub spend_limit_usd_micros: Option<UsdMicros>,
}

/// Sets or clears this session's own `Tokens per run`; `null` is `Unlimited`. Saving a higher limit
/// carries on the run the limit stopped.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTokensPerRunUpdateRequest {
    /// The session.
    pub session_id: SessionId,
    /// The limit, or `null` for `Unlimited`.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<TokensPerRun>")]
    pub tokens_per_run: Option<TokensPerRun>,
}

/// Where a provider session typed in a terminal stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum TerminalProviderSessionState {
    /// A turn is running.
    Working,
    /// No turn is running.
    Idle,
    /// The provider's shared service does not answer for it.
    Unreachable,
}

/// One provider session a person typed in a terminal, inside that provider's shared service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalProviderSession {
    /// The provider.
    pub provider: ProviderId,
    /// The session's name, else the start of its first message, else its thread id.
    pub name: ComposedText,
    /// Whether `name` is the session's own name, which a model may name it by, rather than the
    /// start of its first message or its thread id.
    pub is_named: bool,
    /// The provider's thread id.
    pub thread_id: ComposedText,
    /// Where it stands.
    pub state: TerminalProviderSessionState,
    /// The folder it runs in; absent where the provider names none, as for a session whose read
    /// failed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FilesystemPath")]
    pub folder: Option<FilesystemPath>,
    /// The model it runs on; absent where the provider names none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ComposedText")]
    pub model: Option<ComposedText>,
}

/// The words a person reads for one provider that has sessions typed in a terminal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalSessionProvider {
    /// The provider.
    pub provider: ProviderId,
    /// The provider's name as a person reads it.
    pub name: ProviderDeclarationText,
    /// The command a person types in a terminal to pick up one of the provider's sessions typed
    /// there again.
    pub resume_command: ProviderDeclarationText,
}

/// The provider sessions typed in a terminal, read off the same directory entries the agents'
/// `session_list` names. Empty while the provider's switch that reaches sessions started in a
/// terminal is off.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderTerminalSessionListResponse {
    /// The sessions.
    pub sessions: Vec<TerminalProviderSession>,
    /// Each provider with at least one session in `sessions`, in the provider table's order.
    pub providers: Vec<TerminalSessionProvider>,
}

methods! {
    /// The session-control methods' wire contract: name, procedure type and types.
    pub const SESSION_CONTROL_METHOD_DESCRIPTORS = [
        /// Lists incoming webhook grants without secrets.
        SessionWebhookList = query "session.webhooks.list" {
            mutating: false,
            params: SessionAddressedRequest,
            result: SessionWebhookListResponse,
            refusals: [SessionNotFound],
        },
        /// Grants one sender permission to deliver selected external events.
        SessionWebhookCreate = mutation "session.webhooks.create" {
            mutating: true,
            params: SessionWebhookCreateRequest,
            result: SessionWebhookCreateResponse,
            refusals: [SessionNotFound, SessionChangeRefused],
        },
        /// Revokes a sender and withdraws its queued events.
        SessionWebhookRevoke = mutation "session.webhooks.revoke" {
            mutating: true,
            params: SessionWebhookRevokeRequest,
            result: SessionAcknowledgment,
            refusals: [SessionNotFound, SessionChangeRefused],
        },
        /// Moves the session to a permission level.
        SessionPermissionLevelUpdate = mutation "session.permissionLevel.update" {
            mutating: true,
            params: SessionPermissionLevelUpdateRequest,
            result: SessionPermissionLevelUpdateResponse,
            refusals: [
                SessionNotFound,
                SessionAlreadyClosed,
                SessionChangeRefused,
                ProviderNotFound,
                ProviderUnavailable,
                ProviderTimeout,
                SessionPermissionLevelNotOffered,
                WorkspaceRootUnavailable,
            ],
        },
        /// Answers a usage notice in this session.
        SessionUsageRespond = mutation "session.usage.respond" {
            mutating: true,
            params: SessionUsageAnswerRequest,
            result: SessionAcknowledgment,
            refusals: [SessionNotFound, SessionAlreadyClosed, SessionChangeRefused, ProviderNotFound, ProviderUnavailable, ProviderTimeout],
        },
        /// Sets the session's mode.
        SessionModeUpdate = mutation "session.mode.update" {
            mutating: true,
            params: SessionModeUpdateRequest,
            result: SessionModeUpdateResponse,
            refusals: [
                SessionNotFound,
                SessionAlreadyClosed,
                SessionChangeRefused,
                ProviderNotFound,
                ProviderUnavailable,
                ProviderTimeout,
                SessionModeNotOffered,
            ],
        },
        /// Sets or clears the session's auto-compact bound.
        SessionAutoCompactUpdate = mutation "session.autoCompact.update" {
            mutating: true,
            params: SessionAutoCompactUpdateRequest,
            result: SessionAutoCompactUpdateResponse,
            refusals: [
                SessionNotFound,
                SessionAlreadyClosed,
                SessionChangeRefused,
                ProviderNotFound,
                ProviderUnavailable,
                ProviderTimeout,
            ],
        },
        /// Streams the session's tool server list.
        SessionMcpServerSubscribe = subscription "session.mcpServer.subscribe" {
            mutating: false,
            params: SessionAddressedRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: SessionMcpServerList,
            refusals: [SessionNotFound],
        },
        /// Turns one tool server on or off for the session.
        SessionMcpServerEnabledUpdate = mutation "session.mcpServer.enabled.update" {
            mutating: true,
            params: SessionMcpServerEnabledUpdateRequest,
            result: SessionMcpServerEnabledUpdateResponse,
            refusals: [SessionNotFound, McpServerNotRunning, ProviderUnavailable, ProviderTimeout],
        },
        /// Reads one prompt from a working server, including its arguments.
        SessionMcpPromptRead = query "session.mcpPrompt.read" {
            mutating: false,
            params: SessionMcpPromptReadRequest,
            result: SessionMcpPromptReadResponse,
            refusals: [SessionNotFound, McpServerNotRunning, ProviderUnavailable, ProviderTimeout],
        },
        /// Lists one working server's resources.
        McpResourceList = query "mcp.resource.list" {
            mutating: false,
            params: McpResourceListRequest,
            result: McpResourceListResponse,
            refusals: [SessionNotFound, McpServerNotRunning, ProviderUnavailable, ProviderTimeout],
        },
        /// Applies a provider's session-only command without sending the message to the model.
        SessionProviderCommandAnswer = mutation "session.providerCommand.answer" {
            mutating: true,
            params: SessionProviderCommandRequest,
            result: SessionCommandAnswer,
            refusals: [SessionNotFound,SessionChangeRefused,ProviderNotFound,ProviderUnavailable,ProviderTimeout,ProviderCapabilityUnsupported],
        },
        /// Streams the `/` list's provider half, idle or busy.
        SessionProviderCommandSubscribe = subscription "session.providerCommand.subscribe" {
            mutating: false,
            params: SessionAddressedRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: SessionProviderCommandList,
            refusals: [
                SessionNotFound,
                ProviderNotFound,
                ProviderUnavailable,
                ProviderCapabilityUnsupported,
            ],
        },
        /// Asks a side question.
        SessionSideQuestionAsk = mutation "session.sideQuestion.ask" {
            mutating: true,
            params: SessionSideQuestionAskRequest,
            result: SessionSideQuestionAskResponse,
            refusals: [
                SessionNotFound,
                ProviderNotFound,
                ProviderUnavailable,
                ProviderTimeout,
                SessionSideQuestionRefused,
            ],
        },
        /// The person's compaction of the session's conversation.
        SessionContextCompact = mutation "session.context.compact" {
            mutating: true,
            params: SessionContextCompactRequest,
            result: SessionContextCompactResponse,
            refusals: [
                SessionNotFound,
                SessionAlreadyClosed,
                SessionChangeRefused,
                ProviderNotFound,
                ProviderUnavailable,
                ProviderTimeout,
                ProviderCommandPathNotRunnable,
                ProviderAccountNotFound,
                ProviderAccountNotAuthenticated,
                ProviderAccountCredentialHomeUnavailable,
                ProviderCapabilityUnsupported,
                AgentProviderAxisInvalid,
                ProviderAccountNotRegistered,
                AgentQueueItemPersistenceUnavailable,
                AgentQueueItemRunChanged,
            ],
        },
        /// Queues the provider's own review and answers the queued item.
        SessionCodeReviewStart = mutation "session.codeReview.start" {
            mutating: true,
            params: SessionCodeReviewStartRequest,
            result: AgentQueueItemCreateResponse,
            refusals: [
                SessionNotFound,
                SessionAlreadyClosed,
                SessionChangeRefused,
                ProviderNotFound,
                AgentQueueItemPersistenceUnavailable,
                AgentQueueItemRunChanged,
            ],
        },
        /// Reopens the conversation to take new definitions.
        SessionDefinitionReload = mutation "session.definition.reload" {
            mutating: true,
            params: SessionAddressedRequest,
            result: SessionAcknowledgment,
            refusals: [SessionNotFound],
        },
        /// Sets or clears the session's step bound.
        SessionMaxStepsUpdate = mutation "session.maxSteps.update" {
            mutating: true,
            params: SessionMaxStepsUpdateRequest,
            result: SessionMaxStepsUpdateResponse,
            refusals: [SessionNotFound],
        },
        /// Sets or clears the session's `Spend limit`.
        SessionSpendLimitUpdate = mutation "session.spendLimit.update" {
            mutating: true,
            params: SessionSpendLimitUpdateRequest,
            result: SessionBudgetState,
            refusals: [SessionNotFound, SessionChangeRefused],
        },
        /// Sets or clears the session's `Tokens per run`.
        SessionTokensPerRunUpdate = mutation "session.tokensPerRun.update" {
            mutating: true,
            params: SessionTokensPerRunUpdateRequest,
            result: SessionBudgetState,
            refusals: [SessionNotFound, SessionChangeRefused],
        },
        /// Lists the provider sessions typed in a terminal.
        ProviderTerminalSessionList = query "provider.terminalSession.list" {
            mutating: false,
            params: EmptyPayload,
            result: ProviderTerminalSessionListResponse,
            refusals: [ProviderUnavailable, ProviderTimeout],
        },
    ];
}

/// The module's TypeScript face.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "session/controls/methods",
    doc: "A session's own controls and the reads behind its composer chips, the compaction of its \
          conversation among them. Every method names the session it acts on, and every setting \
          it changes belongs to that session alone.",
    definitions: &[
        Definition::read::<SessionWebhook>(),
        Definition::read::<SessionWebhookCreateRequest>(),
        Definition::read::<SessionWebhookCreateResponse>(),
        Definition::read::<SessionWebhookListResponse>(),
        Definition::read::<SessionWebhookRevokeRequest>(),
        Definition::read::<SessionAddressedRequest>(),
        Definition::read::<SessionAcknowledgment>(),
        Definition::read::<SessionUsageAnswer>(),
        Definition::read::<SessionUsageAnswerRequest>(),
        Definition::read::<PermissionLevel>(),
        Definition::read::<SessionPermissionLevelUpdateRequest>(),
        Definition::read::<SessionPermissionLevelUpdateResponse>(),
        Definition::read::<SessionMode>(),
        Definition::read::<SessionModeUpdateRequest>(),
        Definition::read::<SessionModeUpdateResponse>(),
        Definition::read::<SessionAutoCompactUpdateRequest>(),
        Definition::read::<SessionAutoCompactUpdateResponse>(),
        Definition::read::<SessionMcpServer>(),
        Definition::read::<McpServerSwitchScope>(),
        Definition::read::<SessionMcpServerList>(),
        Definition::read::<SessionMcpServerEnabledUpdateRequest>(),
        Definition::read::<SessionMcpServerEnabledUpdateResponse>(),
        Definition::read::<McpResourceListRequest>(),
        Definition::read::<SessionMcpResource>(),
        Definition::read::<McpResourceListResponse>(),
        Definition::read::<SessionMcpPromptReadRequest>(),
        Definition::read::<SessionMcpPromptReadResponse>(),
        Definition::read::<SessionServerPrompt>(),
        Definition::read::<SessionProviderCommandList>(),
        Definition::read::<SessionProviderCommandRequest>(),
        Definition::read::<SessionCommandChoice>(),
        Definition::read::<SessionCommandAnswer>(),
        Definition::read::<SideQuestionId>(),
        Definition::read::<SideQuestionText>(),
        Definition::read::<SessionSideQuestionAskRequest>(),
        Definition::read::<SessionSideQuestionAskResponse>(),
        Definition::read::<SessionContextCompactRequest>(),
        Definition::read::<SessionReviewTarget>(),
        Definition::read::<SessionCodeReviewStartRequest>(),
        Definition::read::<SessionMaxStepsUpdateRequest>(),
        Definition::read::<SessionMaxStepsUpdateResponse>(),
        Definition::read::<SessionSpendLimitUpdateRequest>(),
        Definition::read::<SessionTokensPerRunUpdateRequest>(),
        Definition::read::<TerminalProviderSessionState>(),
        Definition::read::<TerminalProviderSession>(),
        Definition::read::<TerminalSessionProvider>(),
        Definition::read::<ProviderTerminalSessionListResponse>(),
    ],
    constants: webhooks::TS_CONSTANTS,
    method_tables: &[&SESSION_CONTROL_METHOD_DESCRIPTORS],
};
