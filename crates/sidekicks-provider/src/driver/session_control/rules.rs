//! Changes to project files and to the rules of live sessions.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::approval::ApprovalCategory;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_policy::ask_rule::ProviderAskRule;

/// Which part of a project rule edit the driver should perform.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuleFileChange {
    /// An explicit revoke from the provider's editable rule files.
    Revoke,
    /// Whether the provider still keeps the recorded entry in this project's file.
    InspectKept,
    /// Take the recorded entry out of the file the provider wrote.
    RemoveKept,
    /// Restore a previously present entry after a failed removal.
    RestoreKept,
}

/// One edit or inspection at the provider that originally kept a project rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevokeRuleParams {
    /// The session that made the rule.
    pub session_id: SessionId,
    /// The account of the run that made the rule. Tool-server removal addresses
    /// its provider through the binding and needs no account.
    pub provider_account_id: Option<ProviderAccountId>,
    /// The provider's original spelling.
    pub rule: ProviderAskRule,
    /// The operation on the project file.
    pub file_change: RuleFileChange,
    /// The working folder whose project file holds the rule.
    pub project_folder: PathBuf,
}

/// The rule a live process may still hold after a recorded change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevokedRule {
    /// The provider's original spelling.
    pub rule: ProviderAskRule,
    /// How the approval list describes the rule.
    pub category: ApprovalCategory,
}

/// Reload the committed permissions, including a newly recorded project grant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefreshRulesParams {
    /// The session whose running processes may have taken the rule.
    pub session_id: SessionId,
    /// Present when a revoked rule may require a deferred relaunch.
    pub revoked: Option<RevokedRule>,
}
