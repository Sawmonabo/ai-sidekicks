//! The provider's own rules on this machine: the paths it refuses an agent, and the standing rules
//! read from and revoked in its own files.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::free_form_string::FilesystemPath;
use crate::place::Place;
use crate::provider::account::record::ProviderAccountId;
use crate::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use crate::provider::id::ProviderId;
use crate::provider::settings::{
    PROVIDER_RULE_DECISION_MAX_LEN, PROVIDER_RULE_TEXT_MAX_LEN, PROVIDER_STANDING_RULE_ID_MAX_LEN,
};
use crate::repo::mount::RepoMountId;
use crate::wire::text::{FreeFormText, branded_text};

/// A protected-path pattern or a standing rule's text.
type RuleText = FreeFormText<PROVIDER_RULE_TEXT_MAX_LEN>;

/// Settings a provider skipped or the service could not read in a place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderIgnoredSettings {
    /// The file where the provider named one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FilesystemPath")]
    pub file: Option<FilesystemPath>,
    /// The path a local editor can open, including the distribution for a guest file.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FilesystemPath")]
    pub open_path: Option<FilesystemPath>,
    /// The place whose settings could not be read, including an unavailable distribution.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Place")]
    pub place: Option<Place>,
    /// The account whose read failed when the provider named no file.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderAccountId")]
    pub account_id: Option<ProviderAccountId>,
    /// The provider’s reason with credential text removed, or a brief explanation when absent.
    pub message: FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
}

/// When a provider follows a change to its standing rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[schemars(inline)]
pub enum ProviderRuleEffect {
    /// A running conversation picks up the edit.
    NextToolCall,
    /// A conversation keeps the rules it opened with.
    NewConversations,
}

/// One path an agent is refused on this provider, and where it came from: the credential files
/// the app always protects, or a deny rule in the provider's own configuration, the person's, a
/// project's or an administrator's. Read-only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "source",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ProviderProtectedPath {
    /// A credential file the app always protects.
    BuiltIn {
        /// Where the credential file is protected on a machine with distributions.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Place")]
        place: Option<Place>,
        /// The path pattern.
        pattern: RuleText,
    },
    /// A deny rule in the provider's global configuration.
    Global {
        /// The path pattern.
        pattern: RuleText,
        /// Where the rule's file is, the file's path in that place's form; absent on a computer
        /// without a WSL 2 distribution.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Place")]
        place: Option<Place>,
        /// The file the rule sits in.
        source_path: FilesystemPath,
    },
    /// A deny rule in a project's configuration.
    Project {
        /// The path pattern.
        pattern: RuleText,
        /// The file the rule sits in.
        source_path: FilesystemPath,
        /// The project.
        repo_mount_id: RepoMountId,
    },
    /// A deny rule in settings the provider takes from an administrator and that sit in no file,
    /// such as an organization's cloud-managed settings or a device-management profile.
    Managed {
        /// The path pattern.
        pattern: RuleText,
        /// The project whose read alone brings the rule in; absent for a rule the home's own
        /// settings set.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RepoMountId")]
        repo_mount_id: Option<RepoMountId>,
    },
}

/// The paths one provider refuses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderProtectedPathListResponse {
    /// The provider.
    pub provider: ProviderId,
    /// Its protected paths.
    pub entries: Vec<ProviderProtectedPath>,
    /// Which permission levels enforce the paths.
    pub enforcement: RuleText,
    /// The settings files or places the list could not fully cover.
    pub ignored: Vec<ProviderIgnoredSettings>,
}

branded_text! {
    /// The daemon-minted id of one standing rule, a digest of the rule's place, its file, its
    /// scope, the provider's decision word and its text, so the same text in two places, files,
    /// scopes or decisions names two rules and a file read again gives the same ids.
    pub struct ProviderStandingRuleId(1..=PROVIDER_STANDING_RULE_ID_MAX_LEN);
}

/// Where a standing rule holds: the person's own home, one account's home, or one attached
/// project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ProviderStandingRuleScope {
    /// The person's own home, whose settings every account's sessions load.
    PersonHome {},
    /// One account's home.
    AccountHome {
        /// The account.
        account_id: ProviderAccountId,
    },
    /// One attached project.
    Project {
        /// The project.
        repo_mount_id: RepoMountId,
    },
}

/// One standing rule in the provider's own words: `decision` is the provider's word for what the
/// rule does, and `text` the rule as its file holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderStandingRule {
    /// The rule's id.
    pub rule_id: ProviderStandingRuleId,
    /// Where the rule holds; absent for a rule of the provider's own system settings, which holds
    /// for every account and project on the machine and which the daemon never revokes.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderStandingRuleScope")]
    pub scope: Option<ProviderStandingRuleScope>,
    /// Where the rule's file is, the file's path in that place's form; absent on a computer
    /// without a WSL 2 distribution.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Place")]
    pub place: Option<Place>,
    /// The file the rule sits in, absent for managed settings without a file.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FilesystemPath")]
    pub source_path: Option<FilesystemPath>,
    /// How the provider describes the rule.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RuleText")]
    pub description: Option<RuleText>,
    /// The provider's word for what the rule does.
    pub decision: FreeFormText<PROVIDER_RULE_DECISION_MAX_LEN>,
    /// The rule as its file holds it.
    pub text: RuleText,
}

/// One provider's standing rules on this machine, from every account home in every place and
/// every attached project; an empty list means it holds none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderStandingRuleListResponse {
    /// The provider.
    pub provider: ProviderId,
    /// Its rules.
    pub rules: Vec<ProviderStandingRule>,
    /// The settings files or places the list could not fully cover.
    pub ignored: Vec<ProviderIgnoredSettings>,
    /// When the provider follows a revoke.
    pub effect: ProviderRuleEffect,
}

/// Remove one standing rule where the provider keeps it; the listing says when the change applies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderStandingRuleRevokeRequest {
    /// The provider.
    pub provider: ProviderId,
    /// The rule.
    pub rule_id: ProviderStandingRuleId,
}

/// How a revoke settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[schemars(inline)]
pub enum ProviderStandingRuleRevokeOutcome {
    /// The rule was removed from its file.
    Revoked,
    /// The file no longer held it, so revoking twice settles the same way.
    AlreadyAbsent,
}

/// The reply of a revoke.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderStandingRuleRevokeResponse {
    /// The rule.
    pub rule_id: ProviderStandingRuleId,
    /// How the revoke settled.
    pub outcome: ProviderStandingRuleRevokeOutcome,
}
