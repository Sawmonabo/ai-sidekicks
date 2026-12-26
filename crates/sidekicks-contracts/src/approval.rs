//! Methods and events for answering asks, managing rules and overriding reviewer blocks.
//! Only the daemon raises an ask. A person may keep a rule where the card offers one.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{IntoStaticStr, VariantArray};

use crate::free_form_string::FILE_PATH_MAX_LEN;
use crate::internal::branded::branded_uuid_id;
use crate::jsonrpc::refusal::RefusalCode;
use crate::method::methods;
use crate::provider::tool_call::ToolCallId;
use crate::session::id::SessionId;
use crate::trust_statement::DeviceId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::id::ClientUuid;
use crate::wire::instant::WireInstant;
use crate::wire::record::JsonRecord;
use crate::wire::text::{FreeFormText, NonEmptyText};
use crate::wire::{Never, literal};

pub mod action;
pub mod events;
pub mod holder;

ts_constants! {
    /// Every approval category, for the category each agent tool carries.
    APPROVAL_CATEGORIES = ApprovalCategory::VARIANTS;
    /// The ask no longer exists.
    APPROVAL_NOT_FOUND_CODE = RefusalCode::ApprovalNotFound;
    /// Another answer has already settled this ask.
    APPROVAL_ALREADY_RESOLVED_CODE = RefusalCode::ApprovalAlreadyResolved;
    /// The ask was canceled before this answer reached it.
    APPROVAL_REQUEST_CANCELED_CODE = RefusalCode::ApprovalRequestCanceled;
    /// The card cannot take this answer and remains open.
    APPROVAL_RESOLUTION_INVALID_CODE = RefusalCode::ApprovalResolutionInvalid;
    /// On an answer, the provider took the decision but could not keep its rule.
    APPROVAL_RULE_NOT_KEPT_CODE = RefusalCode::ApprovalRuleNotKept;
}

/// An ask's target scope, free text such as a command or a path.
pub type ApprovalScope = FreeFormText<FILE_PATH_MAX_LEN>;

branded_uuid_id! {
    /// The daemon-minted id of one ask.
    ApprovalRequestId
}

branded_uuid_id! {
    /// The id of one remembered rule: `approval.rule.list` names it and `approval.rule.revoke`
    /// takes it.
    RememberedRuleId
}

branded_uuid_id! {
    /// The daemon-minted id of one block by a provider's own reviewer.
    ReviewerDenialId
}

/// What an ask is about. A plan, an agent's question and a tool server's question are not asks:
/// each is its own record, so none is a category here.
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
pub enum ApprovalCategory {
    /// Running a tool.
    ToolExecution,
    /// Writing a file.
    FileWrite,
    /// Reaching the network.
    NetworkAccess,
    /// A git command that destroys work.
    DestructiveGit,
    /// A workflow gate.
    Gate,
}

/// Where an ask stands. There is no expired state: an ask waits until it is answered, and the only
/// ends besides an answer cancel it with its run, its session or its provider process, or a
/// workflow wait's card with its wait.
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
pub enum ApprovalState {
    /// Waiting on an answer.
    Pending,
    /// Approved.
    Approved,
    /// Declined.
    Rejected,
    /// Ended with its run.
    Canceled,
}

/// The person's answer to an ask.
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
pub enum ApprovalDecision {
    /// Approved.
    Approved,
    /// Declined.
    Rejected,
}

impl ApprovalDecision {
    /// The sense of the rule the decision mints: an approval allows, a decline blocks.
    pub fn remembered_sense(self) -> RememberedRuleSense {
        match self {
            Self::Approved => RememberedRuleSense::Allow,
            Self::Rejected => RememberedRuleSense::Block,
        }
    }
}

literal! {
    /// The decision of an approved ask.
    pub enum ApprovedDecision = "approved";
    /// The decision of a declined ask.
    pub enum RejectedDecision = "rejected";
    /// The trigger of a revoke the person asked for.
    pub enum ExplicitInvalidation = "explicit";
}

/// A remembered rule's reach: this session, kept by the provider for the session, or every session
/// on this project, kept in the provider's own project rule file.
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
pub enum RememberedScopeKind {
    /// This session.
    Session,
    /// Every session on this project.
    Project,
}

/// Whether a rule allows its subject or blocks it. A block is the remembered form of a network
/// decline: that host is refused with no card until the rule is replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RememberedRuleSense {
    /// Allows its subject.
    Allow,
    /// Blocks its subject.
    Block,
}

/// Why the answer does not fit its approval request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalResolutionInvalidReason {
    /// A block on an ask that is not a network request.
    BlockOutsideNetworkAccess,
    /// A rule the ask does not offer.
    RuleNotOffered,
    /// A rule over other words than the subject the card named.
    SubjectMismatch,
    /// A scope other than the one asked.
    EffectiveScopeBroader,
    /// A correction on an ask that cannot be corrected.
    EditNotOffered,
    /// The new command would start unmanaged provider work.
    EditedCommandBlocked,
    /// A correction and a rule together.
    EditWithRule,
}

/// Why a rule requested with an accepted answer could not be fully applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalRuleSaveFailure {
    /// The provider did not confirm the rule was kept.
    ProviderSaveFailed,
    /// The local record failed and no new grant remains to be undone.
    RecordingFailed,
    /// The local record failed and a provider may still apply the rule.
    RollbackFailed,
    /// The new rule was recorded but a replacement or live update failed.
    UpdateFailed,
}

/// Why `approval.requestCanceled` refused a create: the run ended or the session closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalLateCreateReason {
    /// The run ended.
    RunEnded,
    /// The session closed.
    SessionClosed,
}

/// Why a rule ended: the person revoked it, its session ended, or its tool server was removed. A
/// project's rules live in the project's own folder and stay with it.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, IntoStaticStr,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum InvalidationTrigger {
    /// The person revoked it.
    Explicit,
    /// Its session ended.
    SessionEnd,
    /// Its tool server was removed.
    ServerRemoved,
}

/// A rule the person approved. The daemon checks the echoed pattern against the exact words
/// offered for the chosen scope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RememberedScope {
    /// Its reach.
    pub kind: RememberedScopeKind,
    /// Its subject.
    pub pattern: NonEmptyText,
    /// Whether it allows or blocks.
    pub sense: RememberedRuleSense,
}

/// A garde check that a minted rule, where there is one, has `sense`, the sense its decision gives.
fn remembers(
    sense: RememberedRuleSense,
) -> impl Fn(&Option<RememberedScope>, &()) -> garde::Result {
    move |scope, _context| match scope {
        Some(scope) if scope.sense != sense => Err(garde::Error::new(
            "an approval remembers an allow and a decline remembers a block",
        )),
        Some(_) | None => Ok(()),
    }
}

/// Declares `ApprovalResolveRequest` with the members both decisions repeat.
macro_rules! approval_resolve_request {
    ($($(#[doc = $doc:literal])+ $arm:ident { $($fields:tt)* })+) => {
        /// `approval.resolve`: one answer to an ask. A rule's sense agrees with the decision, only
        /// a decline carries `declineReason`, and only an approval carries `editedAction`.
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
        #[serde(
            tag = "decision",
            rename_all = "camelCase",
            rename_all_fields = "camelCase",
            deny_unknown_fields
        )]
        #[garde(allow_unvalidated)]
        pub enum ApprovalResolveRequest {$(
            $(#[doc = $doc])+
            $arm {
                /// The ask.
                approval_request_id: ApprovalRequestId,
                /// Client id echoed on the resolution event.
                client_resolution_id: ClientUuid,
                /// Never broader than what was asked; defaults to the ask's own scope.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "ApprovalScope")]
                effective_scope: Option<ApprovalScope>,
                /// Free-form audit members.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "JsonRecord")]
                audit_metadata: Option<JsonRecord>,
                $($fields)*
            },
        )+}
    };
}

approval_resolve_request! {
    /// An approval.
    Approved {
        /// The command or path as the person changed it on the card before approving: what goes
        /// back to the provider and what the row records as having run.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "NonEmptyText")]
        edited_action: Option<NonEmptyText>,
        /// The person's one-time choice for a terminal request.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "crate::terminal::TerminalDirection")]
        terminal: Option<crate::terminal::TerminalDirection>,
        /// Never present: only a decline carries a reason.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        decline_reason: Option<Never>,
        /// The rule to remember, an allow; absent for a one-time answer.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RememberedScope")]
        #[schemars(extend("type" = "object", "properties" = { "sense": { "const": "allow" } }))]
        #[garde(custom(remembers(RememberedRuleSense::Allow)))]
        remembered_scope: Option<RememberedScope>,
    }
    /// A decline.
    Rejected {
        /// The `why not` line, sent to the agent through the provider's own refusal field.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "NonEmptyText")]
        decline_reason: Option<NonEmptyText>,
        /// Never present: only an approval carries an edited action.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        edited_action: Option<Never>,
        /// A decline grants no terminal access.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        terminal: Option<Never>,
        /// The rule to remember, a block; absent for a one-time answer.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RememberedScope")]
        #[schemars(extend("type" = "object", "properties" = { "sense": { "const": "block" } }))]
        #[garde(custom(remembers(RememberedRuleSense::Block)))]
        remembered_scope: Option<RememberedScope>,
    }
}

/// What an answer settled: the device that answered, the recorded scope and the time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ApprovalResolveResponse {
    /// The ask.
    pub approval_request_id: ApprovalRequestId,
    /// Where it now stands.
    pub state: ApprovalState,
    /// The device that answered.
    pub device_id: DeviceId,
    /// The recorded scope.
    pub effective_scope: ApprovalScope,
    /// When.
    #[garde(dive)]
    pub resolved_at: WireInstant,
}

/// `approval.list`: one page of the session's asks, oldest first, optionally narrowed by state or
/// category; past the first page, the previous page's `nextCursor`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ApprovalListRequest {
    /// The session.
    pub session_id: SessionId,
    /// Continue after this ask, the previous page's last; one the session does not hold is
    /// refused as `approval.notFound`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ApprovalRequestId")]
    pub after_cursor: Option<ApprovalRequestId>,
    /// Only asks in this state.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ApprovalState")]
    pub state: Option<ApprovalState>,
    /// Only asks of this category.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ApprovalCategory")]
    pub category: Option<ApprovalCategory>,
}

/// Declares `ApprovalProjectionRow` with the members every state repeats.
macro_rules! approval_projection_row {
    (
        unresolved: [$($(#[doc = $unresolved_doc:literal])+ $unresolved:ident),+ $(,)?],
        resolved: [$($resolved:tt)+] $(,)?
    ) => {
        approval_projection_row! {
            @arms
            $($(#[doc = $unresolved_doc])+ $unresolved {
                /// Never present on an unresolved ask.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Never")]
                resolved_at: Option<Never>,
                /// Never present on an unresolved ask.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Never")]
                decision: Option<Never>,
                /// Never present on an unresolved ask.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Never")]
                device_id: Option<Never>,
                /// Never present on an unresolved ask.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Never")]
                effective_scope: Option<Never>,
                /// Never present on an unresolved ask.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Never")]
                remembered_scope: Option<Never>,
            })+
            $($resolved)+
        }
    };
    (@arms $($(#[doc = $doc:literal])+ $arm:ident { $($fields:tt)* })+) => {
        /// One ask as the card draws it. A resolved ask carries `resolvedAt`, `decision`,
        /// `deviceId` and `effectiveScope`, its decision is its state, and only it may carry a
        /// minted rule, with the sense its decision gives; no other ask carries any of them. The
        /// project scope is offered only beside a standing allow.
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
        #[serde(
            tag = "state",
            rename_all = "camelCase",
            rename_all_fields = "camelCase",
            deny_unknown_fields
        )]
        #[garde(allow_unvalidated)]
        #[garde(custom(offers_the_project_only_beside_a_standing_allow))]
        #[schemars(extend(
            "type" = "object",
            "if" = {
                "type": "object",
                "properties": { "projectScopeOffered": { "const": true } },
                "required": ["projectScopeOffered"],
            },
            "then" = {
                "type": "object",
                "properties": { "standingAllowOffered": { "const": true } },
            },
        ))]
        pub enum ApprovalProjectionRow {$(
            $(#[doc = $doc])+
            $arm {
                /// The ask.
                id: ApprovalRequestId,
                /// What holds it open: an agent run or a workflow wait.
                holder: holder::ApprovalHolder,
                /// Who asked.
                requested_by: NonEmptyText,
                /// What it is about.
                category: ApprovalCategory,
                /// Its target scope.
                scope: ApprovalScope,
                /// What it would touch, as the provider described it, the action aside, which
                /// `action` carries.
                resource_descriptor: JsonRecord,
                /// A request for one terminal operation, including the choice once approved.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "crate::terminal::TerminalDirection")]
                terminal: Option<crate::terminal::TerminalDirection>,
                /// The words on the standing allow for this session.
                subject: NonEmptyText,
                /// The provider's own line saying why this action stopped, control characters and
                /// escape codes stripped; absent where the provider sent none.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "NonEmptyText")]
                reason: Option<NonEmptyText>,
                /// What the ask would do and to what, whole, which the card shows in its
                /// fixed-width block; absent on a workflow gate's ask, which holds no action.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "action::ApprovalAction")]
                action: Option<action::ApprovalAction>,
                /// The held tool call's id, where the provider named one, as the call's own
                /// transcript row carries it.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "ToolCallId")]
                tool_call_id: Option<ToolCallId>,
                /// False where the provider forbids a standing allow; the card then draws only
                /// `Decline` and `Approve once`.
                standing_allow_offered: bool,
                /// Whether that standing allow may also be written for the whole project: false
                /// on a chat, which has no project, and on a workflow command step's ask, which no
                /// provider relayed.
                project_scope_offered: bool,
                /// The command prefix offered for the project when the session allows only the
                /// exact command. Both scopes use the subject for other actions.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "NonEmptyText")]
                project_command_prefix: Option<NonEmptyText>,
                /// When it was raised.
                #[garde(dive)]
                created_at: WireInstant,
                /// When it last changed.
                #[garde(dive)]
                updated_at: WireInstant,
                $($fields)*
            },
        )+}

        impl ApprovalProjectionRow {
            /// Whether the row offers a standing allow, and whether it offers the project scope.
            fn offers(&self) -> (bool, bool) {
                match self {$(
                    Self::$arm { standing_allow_offered, project_scope_offered, .. } => {
                        (*standing_allow_offered, *project_scope_offered)
                    }
                )+}
            }
        }
    };
}

approval_projection_row! {
    unresolved: [
        /// Waiting on an answer.
        Pending,
        /// Ended with its run.
        Canceled,
    ],
    resolved: [
    /// Approved.
    Approved {
        /// When it was answered.
        #[garde(dive)]
        resolved_at: WireInstant,
        /// Always `approved`.
        decision: ApprovedDecision,
        /// The device that answered.
        device_id: DeviceId,
        /// The recorded scope.
        effective_scope: ApprovalScope,
        /// The rule the answer minted, an allow.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RememberedScope")]
        #[schemars(extend("type" = "object", "properties" = { "sense": { "const": "allow" } }))]
        #[garde(custom(remembers(RememberedRuleSense::Allow)))]
        remembered_scope: Option<RememberedScope>,
    }
    /// Declined.
    Rejected {
        /// When it was answered.
        #[garde(dive)]
        resolved_at: WireInstant,
        /// Always `rejected`.
        decision: RejectedDecision,
        /// The device that answered.
        device_id: DeviceId,
        /// The recorded scope.
        effective_scope: ApprovalScope,
        /// The rule the answer minted, a block.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RememberedScope")]
        #[schemars(extend("type" = "object", "properties" = { "sense": { "const": "block" } }))]
        #[garde(custom(remembers(RememberedRuleSense::Block)))]
        remembered_scope: Option<RememberedScope>,
    }
    ],
}

/// Refuses a row that offers the project scope without a standing allow beside it.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "garde passes a check's context by reference"
)]
fn offers_the_project_only_beside_a_standing_allow(
    row: &ApprovalProjectionRow,
    (): &(),
) -> garde::Result {
    match row.offers() {
        (false, true) => Err(garde::Error::new(
            "the project scope is offered only beside a standing allow",
        )),
        (true, _) | (false, false) => Ok(()),
    }
}

/// One page of the session's asks, each listed once across pages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApprovalListResponse {
    /// The asks, oldest first, as many as fit one page.
    #[garde(dive)]
    pub approvals: Vec<ApprovalProjectionRow>,
    /// Where the next page starts, this page's last ask; absent on the last page.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ApprovalRequestId")]
    #[garde(skip)]
    pub next_cursor: Option<ApprovalRequestId>,
}

/// `approval.rule.list`: the rules in force on one session, its own and its project's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ApprovalRuleListRequest {
    /// The session.
    pub session_id: SessionId,
}

/// One rule in force, as the inspector's row reads it: what it does, and the derived subject and
/// the scope in words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct RememberedRule {
    /// The rule.
    pub rule_id: RememberedRuleId,
    /// What it is about.
    pub category: ApprovalCategory,
    /// Its reach, subject and sense.
    pub scope: RememberedScope,
    /// When it was granted.
    #[garde(dive)]
    pub granted_at: WireInstant,
}

/// The rules in force.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApprovalRuleListResponse {
    /// The rules.
    #[garde(dive)]
    pub rules: Vec<RememberedRule>,
}

/// `approval.rule.revoke`: revokes one rule; a project rule's revoke removes it from the provider's
/// project rule file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ApprovalRuleRevokeRequest {
    /// The rule.
    pub rule_id: RememberedRuleId,
}

/// A revocation's receipt. A revocation through this call is always `explicit`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ApprovalRuleRevokeResponse {
    /// The rule.
    pub rule_id: RememberedRuleId,
    /// When.
    #[garde(dive)]
    pub revoked_at: WireInstant,
    /// Always `explicit`.
    pub invalidation_trigger: ExplicitInvalidation,
}

/// Allow one retry of an action blocked by the provider’s reviewer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ApprovalDenialOverrideRequest {
    /// The session.
    pub session_id: SessionId,
    /// The block.
    pub denial_id: ReviewerDenialId,
}

/// When the block was allowed once, the first time it was.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ApprovalDenialOverrideResponse {
    /// The block.
    pub denial_id: ReviewerDenialId,
    /// When it was allowed.
    #[garde(dive)]
    pub overridden_at: WireInstant,
}

methods! {
    /// The `approval.*` methods a client calls.
    pub const APPROVAL_METHOD_DESCRIPTORS = [
        /// Answers an ask.
        ApprovalResolve = mutation "approval.resolve" {
            mutating: true,
            params: ApprovalResolveRequest,
            result: ApprovalResolveResponse,
            refusals: [
                ApprovalNotFound,
                ApprovalAlreadyResolved,
                ApprovalRequestCanceled,
                ApprovalResolutionInvalid,
                ApprovalPersistenceUnavailable,
                ApprovalRuleNotKept,
                ProviderUnavailable,
                ProviderTimeout,
            ],
        },
        /// The session's asks.
        ApprovalList = query "approval.list" {
            mutating: false,
            params: ApprovalListRequest,
            result: ApprovalListResponse,
            refusals: [SessionNotFound, ApprovalNotFound],
        },
        /// The rules in force on a session.
        ApprovalRuleList = query "approval.rule.list" {
            mutating: false,
            params: ApprovalRuleListRequest,
            result: ApprovalRuleListResponse,
            refusals: [SessionNotFound],
        },
        /// Revokes one rule.
        ApprovalRuleRevoke = mutation "approval.rule.revoke" {
            mutating: true,
            params: ApprovalRuleRevokeRequest,
            result: ApprovalRuleRevokeResponse,
            refusals: [ApprovalRuleNotFound, ApprovalRuleAlreadyRevoked, ApprovalRuleNotKept],
        },
        /// Allows once an action the provider's reviewer blocked.
        ApprovalDenialOverride = mutation "approval.denial.override" {
            mutating: true,
            params: ApprovalDenialOverrideRequest,
            result: ApprovalDenialOverrideResponse,
            refusals: [
                SessionNotFound,
                ApprovalDenialNotFound,
                ApprovalDenialNotOverridable,
                SessionAlreadyClosed,
                SessionChangeRefused,
                ProviderNotFound,
                ProviderUnavailable,
                ProviderTimeout,
            ],
        },
    ];
}

/// The TypeScript module of approvals.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "approval",
    doc: "The approval contract: answering an agent's ask, the pending asks, the remembered \
          rules, allowing a reviewer's block once, and the `approval.*` event payloads.",
    definitions: &[
        Definition::read::<ApprovalRequestId>(),
        Definition::read::<RememberedRuleId>(),
        Definition::read::<ReviewerDenialId>(),
        Definition::read::<holder::ApprovalHolder>(),
        Definition::read::<action::ApprovalAction>(),
        Definition::read::<ApprovalCategory>(),
        Definition::read::<ApprovalState>(),
        Definition::read::<ApprovalDecision>(),
        Definition::read::<RememberedScopeKind>(),
        Definition::read::<RememberedRuleSense>(),
        Definition::read::<ApprovalResolutionInvalidReason>(),
        Definition::read::<ApprovalRuleSaveFailure>(),
        Definition::read::<ApprovalLateCreateReason>(),
        Definition::read::<InvalidationTrigger>(),
        Definition::read::<RememberedScope>(),
        Definition::read::<ApprovalResolveRequest>().checked(),
        Definition::read::<ApprovalResolveResponse>(),
        Definition::read::<ApprovalListRequest>(),
        Definition::read::<ApprovalProjectionRow>().checked(),
        Definition::read::<ApprovalListResponse>(),
        Definition::read::<ApprovalRuleListRequest>(),
        Definition::read::<RememberedRule>().checked(),
        Definition::read::<ApprovalRuleListResponse>(),
        Definition::read::<ApprovalRuleRevokeRequest>(),
        Definition::read::<ApprovalRuleRevokeResponse>(),
        Definition::read::<ApprovalDenialOverrideRequest>(),
        Definition::read::<ApprovalDenialOverrideResponse>(),
        Definition::read::<events::ApprovalRequestedPayload>(),
        Definition::read::<events::ApprovalResolvedPayload>(),
        Definition::read::<events::ApprovalCanceledPayload>(),
        Definition::read::<events::ApprovalRuleRememberedPayload>(),
        Definition::read::<events::ApprovalRuleRevokedPayload>(),
        Definition::read::<events::ApprovalReviewerDeniedPayload>(),
        Definition::read::<events::ApprovalDenialOverriddenPayload>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&APPROVAL_METHOD_DESCRIPTORS],
};
