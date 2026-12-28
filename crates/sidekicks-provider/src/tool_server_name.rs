//! The names each provider sees for the daemon's own tool servers, where every daemon tool and
//! hook reaches the model, and the namespaces the app must keep distinct from personal servers.

use sidekicks_contracts::mcp::server::McpServerName;

/// The daemon's own tool server's name, as every provider session lists it.
pub const DAEMON_TOOL_SERVER_NAME: &str = "sidekicks";

/// The name of the daemon's tool server that carries its hooks, as every provider session lists
/// it.
pub const DAEMON_HOOKS_TOOL_SERVER_NAME: &str = "sidekicks_hooks";

/// The name of the daemon's tool server for the tools a provider that defers only a whole server
/// keeps behind its tool search, the workflow and browser tools; it prefixes those tools' names
/// there, which a person's approval rules can match.
pub const DAEMON_DEFERRED_TOOL_SERVER_NAME: &str = "sidekicks_workflow_browser";

/// The names of every one of the daemon's own tool servers, for a provider whose sessions carry
/// all of them.
pub const DAEMON_TOOL_SERVER_NAMES: &[&str] = &[
    DAEMON_TOOL_SERVER_NAME,
    DAEMON_DEFERRED_TOOL_SERVER_NAME,
    DAEMON_HOOKS_TOOL_SERVER_NAME,
];

/// Server namespaces used to route calls. The provider's add command decides
/// which names are valid within the person's namespace.
pub struct McpServerNameRule {
    matched_part: fn(&str) -> Option<&str>,
    provider_names: &'static [&'static str],
    daemon_names: &'static [&'static str],
}

/// A server name that would collide with a routed tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum McpServerNameRefusal {
    /// The provider keeps the name for a server of its own.
    #[error("the provider keeps this server name for a server of its own")]
    KeptByProvider,
    /// The app keeps the name for its own tool servers.
    #[error("the app keeps this server name for its own tool servers")]
    KeptByDaemon,
}

impl McpServerNameRule {
    /// The part a tool call identifies and the servers it must not impersonate.
    pub const fn new(
        matched_part: fn(&str) -> Option<&str>,
        provider_names: &'static [&'static str],
        daemon_names: &'static [&'static str],
    ) -> Self {
        Self {
            matched_part,
            provider_names,
            daemon_names,
        }
    }

    /// Refuses collisions before a provider can write a declaration.
    pub fn check_namespace(&self, name: &McpServerName) -> Result<(), McpServerNameRefusal> {
        let Some(part) = (self.matched_part)(name.as_str()) else {
            return Ok(());
        };
        if self.provider_names.contains(&part) {
            return Err(McpServerNameRefusal::KeptByProvider);
        }
        if self.daemon_names.contains(&part) {
            return Err(McpServerNameRefusal::KeptByDaemon);
        }
        Ok(())
    }
}
