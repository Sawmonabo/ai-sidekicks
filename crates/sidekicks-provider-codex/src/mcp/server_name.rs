//! Server names the session's tool routing must keep distinct.

use sidekicks_provider::tool_server_name::{DAEMON_TOOL_SERVER_NAMES, McpServerNameRule};

/// The provider-owned catalog of connected `ChatGPT` apps.
pub(crate) const APPS_SERVER: &str = "codex_apps";

/// Codex's tool-server name rule; a Codex session carries every one of the daemon's servers.
pub(crate) const CODEX_MCP_SERVER_NAMES: McpServerNameRule = McpServerNameRule::new(
    // The whole name: Codex keeps its apps server's name exactly.
    |name| Some(name),
    &[APPS_SERVER],
    DAEMON_TOOL_SERVER_NAMES,
);

#[cfg(test)]
mod tests {
    use sidekicks_contracts::mcp::server::McpServerName;
    use sidekicks_provider::tool_server_name::McpServerNameRefusal::{
        KeptByDaemon, KeptByProvider,
    };

    use super::CODEX_MCP_SERVER_NAMES;

    #[test]
    fn tool_server_names_cannot_claim_a_reserved_namespace() {
        for (name, expected) in [
            ("@scope/pkg:1", Ok(())),
            ("codex_apps", Err(KeptByProvider)),
            ("sidekicks", Err(KeptByDaemon)),
            ("sidekicks_workflow_browser", Err(KeptByDaemon)),
        ] {
            let name = McpServerName::new(name.to_owned()).expect("a server name");
            assert_eq!(
                CODEX_MCP_SERVER_NAMES.check_namespace(&name),
                expected,
                "{name:?}"
            );
        }
    }
}
