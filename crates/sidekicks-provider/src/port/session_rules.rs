//! Where a driver reads the standing rules in force on a session, so what it hands its provider
//! (its flag settings, or the calls it holds) carries every rule the person made and none they
//! took back.

use std::error::Error;

use futures::future::BoxFuture;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_policy::ask_rule::ProviderAskRule;

use crate::port::permission_ask::{McpToolAsk, ProviderAskAction};

/// A revoked rule as its ask recorded it. A tool's subject is its own name, and the current
/// session resolves the recorded server again before asking about another call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevokedRule {
    /// The rule that stopped applying.
    pub rule: ProviderAskRule,
    /// The recorded binding, absent for calls outside server governance.
    pub tool_server: Option<McpServerBindingRef>,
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

    /// Finds a revoked rule with no replacement. Matches a known server tool by its binding and
    /// name, or a hook by its exact recorded spelling. Fails when the rules cannot be read.
    fn find_revoked_rule(
        &self,
        session_id: SessionId,
        action: ProviderAskAction,
        mcp_tool: Option<McpToolAsk>,
    ) -> BoxFuture<'_, Result<Option<RevokedRule>, Box<dyn Error + Send + Sync>>>;
}
