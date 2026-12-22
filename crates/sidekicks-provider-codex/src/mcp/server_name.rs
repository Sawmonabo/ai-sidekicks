//! Codex's rule for the tool-server names a person may write: letters, digits, hyphens,
//! underscores, colons, at signs, slashes and dots, with its own apps server's name kept, matched
//! whole.

use sidekicks_provider::tool_server_name::{DAEMON_TOOL_SERVER_NAMES, McpServerNameRule};

/// The provider-owned catalog of connected ChatGPT apps.
pub(crate) const APPS_SERVER: &str = "codex_apps";

/// Codex's tool-server name rule; a Codex session carries every one of the daemon's servers.
pub(crate) const CODEX_MCP_SERVER_NAMES: McpServerNameRule = McpServerNameRule::new(
    is_allowed_character,
    "letters, digits, hyphens, underscores, colons, at signs, slashes and dots",
    // The whole name: Codex keeps its apps server's name exactly.
    |name| Some(name),
    &[APPS_SERVER],
    &[],
    DAEMON_TOOL_SERVER_NAMES,
);

fn is_allowed_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | ':' | '@' | '/' | '.')
}

#[cfg(test)]
mod tests {
    use sidekicks_contracts::mcp::server::McpServerName;
    use sidekicks_provider::tool_server_name::McpServerNameRefusal::{
        Characters, KeptByDaemon, KeptByProvider,
    };

    use super::CODEX_MCP_SERVER_NAMES;

    #[test]
    fn tool_server_names_cannot_claim_a_reserved_namespace() {
        for (name, expected) in [
            ("@scope/pkg:1", Ok(())),
            ("codex_apps", Err(KeptByProvider)),
            ("sidekicks", Err(KeptByDaemon)),
            ("sidekicks_workflow_browser", Err(KeptByDaemon)),
            (
                "a b",
                Err(Characters {
                    allowed: "letters, digits, hyphens, underscores, colons, at signs, \
                              slashes and dots",
                }),
            ),
        ] {
            let name = McpServerName::new(name.to_owned()).expect("a server name");
            assert_eq!(CODEX_MCP_SERVER_NAMES.check(&name), expected, "{name:?}");
        }
    }
}
