//! The names each provider sees for the daemon's own tool servers, where every daemon tool and
//! hook reaches the model, and each provider's rule for which tool-server names a person may write.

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

/// A provider's rule for the tool-server names a person may write: the characters it takes, the
/// names it keeps whole, the part of a name it matches against the names it keeps for itself, and
/// the daemon's server names its sessions carry, which a person's server may not take.
pub struct McpServerNameRule {
    is_allowed_character: fn(char) -> bool,
    allowed_characters: &'static str,
    matched_part: fn(&str) -> Option<&str>,
    reserved_parts: &'static [&'static str],
    reserved_whole: &'static [&'static str],
    daemon_names: &'static [&'static str],
}

/// Why a provider refuses a tool-server name; its words quote no name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum McpServerNameRefusal {
    /// The name holds a character the provider does not take.
    #[error("the server name may hold only {allowed}")]
    Characters {
        /// The characters the provider takes, in words.
        allowed: &'static str,
    },
    /// The provider keeps the name for a server of its own.
    #[error("the provider keeps this server name for a server of its own")]
    KeptByProvider,
    /// The app keeps the name for its own tool servers.
    #[error("the app keeps this server name for its own tool servers")]
    KeptByDaemon,
}

impl McpServerNameRule {
    /// A rule taking the characters `is_allowed_character` accepts, which `allowed_characters`
    /// names in words, refusing each of `reserved_whole` matched whole and each name whose
    /// `matched_part` is one of `reserved_parts` or one of `daemon_names`, the daemon's tool
    /// servers the provider's sessions carry.
    pub const fn new(
        is_allowed_character: fn(char) -> bool,
        allowed_characters: &'static str,
        matched_part: fn(&str) -> Option<&str>,
        reserved_parts: &'static [&'static str],
        reserved_whole: &'static [&'static str],
        daemon_names: &'static [&'static str],
    ) -> Self {
        Self {
            is_allowed_character,
            allowed_characters,
            matched_part,
            reserved_parts,
            reserved_whole,
            daemon_names,
        }
    }

    /// Whether the provider takes `name` for a server a person writes; refuses a character it does
    /// not take, then a name it keeps whole, then a matched part it or the daemon keeps.
    pub fn check(&self, name: &McpServerName) -> Result<(), McpServerNameRefusal> {
        let name = name.as_str();
        if !name.chars().all(self.is_allowed_character) {
            return Err(McpServerNameRefusal::Characters {
                allowed: self.allowed_characters,
            });
        }
        if self.reserved_whole.contains(&name) {
            return Err(McpServerNameRefusal::KeptByProvider);
        }
        let Some(part) = (self.matched_part)(name) else {
            return Ok(());
        };
        if self.reserved_parts.contains(&part) {
            return Err(McpServerNameRefusal::KeptByProvider);
        }
        if self.daemon_names.contains(&part) {
            return Err(McpServerNameRefusal::KeptByDaemon);
        }
        Ok(())
    }
}
