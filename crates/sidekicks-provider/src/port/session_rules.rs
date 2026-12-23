//! Where a driver reads the standing rules in force on a session, so what it hands its provider
//! (its flag settings, or the calls it holds) carries every rule the person made and none they
//! took back.

use std::error::Error;

use futures::future::BoxFuture;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpToolName};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_policy::ask_rule::ProviderAskRule;

use crate::port::permission_ask::{McpToolAsk, ProviderAskAction};

/// A tool the provider identified on the call that created a rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedTool {
    /// The declaration that supplied the call.
    pub binding: McpServerBindingRef,
    /// The tool's own name on its server.
    pub name: McpToolName,
}

/// What the hook must check before the provider can reuse a standing allowance.
pub enum SessionRuleCheck {
    /// No grant needs intervention.
    Continue,
    /// The provider may still hold an allowance the person removed.
    Prompt,
    /// Only this recorded pair matches the spelling. Verify it against the running session.
    Recorded {
        /// The exact pair the provider reported for this session.
        tool: Box<RecordedTool>,
        /// Whether a rule for that pair is still in force.
        is_active: bool,
    },
}

/// The approval pipeline's read of the rules in force on a session, its own and its project's,
/// registered through a `PortRegistration`; until it is, a session holds none. A revoked rule is
/// one the session made and the person revoked since, which a provider that cannot drop a rule
/// itself must hold the next call on.
pub trait SessionRulePort: Send + Sync {
    /// The rules in force on `session_id`, oldest first. An error when they could not be read.
    fn read_session_rules(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<Vec<ProviderAskRule>, Box<dyn Error + Send + Sync>>>;

    /// Whether a revoked rule or a provider grant for another binding requires a prompt.
    /// An unresolved hook can only match a grant by its recorded spelling.
    fn check_rule(
        &self,
        session_id: SessionId,
        action: ProviderAskAction,
        mcp_tool: Option<McpToolAsk>,
    ) -> BoxFuture<'_, Result<SessionRuleCheck, Box<dyn Error + Send + Sync>>>;
}
