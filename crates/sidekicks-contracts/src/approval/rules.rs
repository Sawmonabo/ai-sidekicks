//! Listing and revoking the rules in force on a session and its project.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{ApprovalCategory, ExplicitInvalidation, RememberedRuleId, RememberedScope};
use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::mcp::server::McpServerBindingRef;
use crate::session::id::SessionId;
use crate::wire::instant::WireInstant;
use crate::wire::text::FreeFormText;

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
    /// The server the person authorized, kept separate from the literal scope pattern.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpServerBindingRef")]
    pub tool_server: Option<McpServerBindingRef>,
    /// The tool word used in the transcript. The literal target still governs authorization.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<EVENT_FIELD_MAX_LEN>")]
    pub tool_word: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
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
