//! Server names the session's tool routing must keep distinct.

use sidekicks_provider::tool_server_name::{
    DAEMON_HOOKS_TOOL_SERVER_NAME, DAEMON_TOOL_SERVER_NAME, McpServerNameRule,
};

/// Claude Code's tool-server name rule.
pub(crate) const CLAUDE_MCP_SERVER_NAMES: McpServerNameRule = McpServerNameRule::new(
    matched_part,
    &[],
    &[DAEMON_TOOL_SERVER_NAME, DAEMON_HOOKS_TOOL_SERVER_NAME],
);

// The text before the first `__` of the name followed by `__`, as Claude Code reads a server's
// name out of its tools' names; `None` where that text is empty.
fn matched_part(name: &str) -> Option<&str> {
    let end = name
        .find("__")
        .unwrap_or_else(|| name.strip_suffix('_').unwrap_or(name).len());
    let part = &name[..end];
    (!part.is_empty()).then_some(part)
}

#[cfg(test)]
mod tests {
    use sidekicks_contracts::mcp::server::McpServerName;
    use sidekicks_provider::tool_server_name::McpServerNameRefusal::KeptByDaemon;

    use super::CLAUDE_MCP_SERVER_NAMES;

    #[test]
    fn tool_server_names_cannot_claim_a_reserved_namespace() {
        for (name, expected) in [
            ("workspace_x", Ok(())),
            ("sidekicks__x", Err(KeptByDaemon)),
            ("sidekicks_hooks", Err(KeptByDaemon)),
            // A Claude Code session carries no deferred entry, so its name is the person's to use.
            ("sidekicks_workflow_browser", Ok(())),
        ] {
            let name = McpServerName::new(name.to_owned()).expect("a server name");
            assert_eq!(
                CLAUDE_MCP_SERVER_NAMES.check_namespace(&name),
                expected,
                "{name:?}"
            );
        }
    }
}
