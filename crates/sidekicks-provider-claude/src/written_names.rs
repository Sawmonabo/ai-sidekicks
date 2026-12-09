//! The forms Claude Code writes a name in when it writes text.

use sidekicks_provider::driver::written_name::{
    WrittenNameForm, WrittenNameKind, WrittenNameSpelling,
};

/// Every form Claude Code writes a name of each kind in: a command or skill as `/name`, an agent
/// as `@agent-name` or `@"name (agent)"`, a tool server's tool as `mcp__<server>__<tool>`, and its
/// prompt as `/<server>:<prompt> (MCP)` or `/mcp__<server>__<prompt>`.
pub(super) const CLAUDE_WRITTEN_NAME_FORMS: [WrittenNameForm; 7] = [
    WrittenNameForm {
        kind: WrittenNameKind::Command,
        opening: "/",
        joiner: "",
        closing: "",
        server_spelling: WrittenNameSpelling::Unchanged,
        name_spelling: WrittenNameSpelling::Unchanged,
        fit: None,
    },
    WrittenNameForm {
        kind: WrittenNameKind::Skill,
        opening: "/",
        joiner: "",
        closing: "",
        server_spelling: WrittenNameSpelling::Unchanged,
        name_spelling: WrittenNameSpelling::Unchanged,
        fit: None,
    },
    WrittenNameForm {
        kind: WrittenNameKind::Agent,
        opening: "@agent-",
        joiner: "",
        closing: "",
        server_spelling: WrittenNameSpelling::Unchanged,
        name_spelling: WrittenNameSpelling::Unchanged,
        fit: None,
    },
    WrittenNameForm {
        kind: WrittenNameKind::Agent,
        opening: "@\"",
        joiner: "",
        closing: " (agent)\"",
        server_spelling: WrittenNameSpelling::Unchanged,
        name_spelling: WrittenNameSpelling::Unchanged,
        fit: None,
    },
    WrittenNameForm {
        kind: WrittenNameKind::ToolServerTool,
        opening: "mcp__",
        joiner: "__",
        closing: "",
        server_spelling: WrittenNameSpelling::ToolNameSafe,
        name_spelling: WrittenNameSpelling::Unchanged,
        fit: None,
    },
    WrittenNameForm {
        kind: WrittenNameKind::ToolServerPrompt,
        opening: "/",
        joiner: ":",
        closing: " (MCP)",
        server_spelling: WrittenNameSpelling::Unchanged,
        name_spelling: WrittenNameSpelling::Unchanged,
        fit: None,
    },
    WrittenNameForm {
        kind: WrittenNameKind::ToolServerPrompt,
        opening: "/mcp__",
        joiner: "__",
        closing: "",
        server_spelling: WrittenNameSpelling::ToolNameSafe,
        name_spelling: WrittenNameSpelling::Unchanged,
        fit: None,
    },
];

#[cfg(test)]
mod tests {
    use sidekicks_provider::driver::written_name::WrittenNameKind;

    use super::CLAUDE_WRITTEN_NAME_FORMS;

    #[test]
    fn tool_names_fit_the_wire_spelling() {
        for (kind, server, name, expected) in [
            (
                WrittenNameKind::ToolServerPrompt,
                "my.server",
                "review",
                &["/my.server:review (MCP)", "/mcp__my_server__review"][..],
            ),
            (
                WrittenNameKind::ToolServerTool,
                "my-server",
                "list-prs",
                &["mcp__my-server__list-prs"],
            ),
        ] {
            let written: Vec<_> = CLAUDE_WRITTEN_NAME_FORMS
                .iter()
                .filter(|form| form.kind == kind)
                .map(|form| form.write(Some(server), name))
                .collect();
            assert_eq!(written, expected, "{name}");
        }
    }
}
