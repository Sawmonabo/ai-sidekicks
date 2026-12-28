//! Claude Code's agent front matter. Leave permissionMode in the source. A file's maxTurns
//! belongs to the provider, separate from any application turn cap saved alongside the file.

use std::path::Path;

use serde::Deserialize;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::agent::definition::{
    AgentHooks, AgentMemoryScope, AgentNativeAccess, ProviderLoadError, ToolName,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::driver::native_helpers::{
    HelperBehavior, HelperServer, NativeAgentOptions,
};
use sidekicks_std::yaml::{FrontMatterEdit, read_front_matter, split_front_matter};

use super::{
    AgentFileChange, AgentFileRecord, AgentFileWriteError, FileIssue, KeyChange, load_failure,
    tool_list_value,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeAgentFrontMatter {
    name: ToolName,
    description: String,
    tools: Option<ClaudeToolList>,
    disallowed_tools: Option<ClaudeToolList>,
    model: Option<ProviderToken>,
    effort: Option<ClaudeEffort>,
    max_turns: Option<SafeInt<1>>,
    hooks: Option<serde_json::Value>,
    mcp_servers: Option<serde_json::Value>,
    memory: Option<AgentMemoryScope>,
    #[serde(flatten)]
    behavior: HelperBehavior,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ClaudeEffort {
    Name(ProviderToken),
    Tokens(i64),
}

// A native file accepts either form. The initialization request accepts arrays only.
#[derive(Deserialize)]
#[serde(untagged)]
enum ClaudeToolList {
    List(Vec<String>),
    Line(String),
}

impl ClaudeToolList {
    fn names(self) -> Vec<String> {
        match self {
            Self::List(names) => names,
            Self::Line(line) => line
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect(),
        }
    }
}

/// Read an agent for its source provider alone. Plugin files cannot introduce hooks or
/// scoped servers even if those members are valid in the higher-priority initialization map.
pub fn read_claude_agent_file(
    text: &str,
    provider: &ProviderId,
    plugin: bool,
) -> Result<AgentFileRecord, ProviderLoadError> {
    let front_matter = split_front_matter(text)
        .map_err(|failure| load_failure(provider, &failure.to_string()))?
        .ok_or_else(|| load_failure(provider, "The file has no front matter"))?;
    let read: ClaudeAgentFrontMatter = read_front_matter(front_matter.yaml)
        .map_err(|failure| load_failure(provider, &FileIssue::yaml(&failure).to_string()))?;
    let tool_allowlist = read
        .tools
        .map(|list| {
            list.names()
                .into_iter()
                .map(ToolName::new)
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()
        .map_err(|failure| load_failure(provider, &failure.to_string()))?;
    let disallowed_tools = read
        .disallowed_tools
        .map(|list| {
            list.names()
                .into_iter()
                .map(|rule| {
                    NonEmptyText::new(rule)
                        .ok_or_else(|| load_failure(provider, "An excluded tool must have a name."))
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?
        .filter(|rules| !rules.is_empty());
    let effort = match read.effort {
        Some(ClaudeEffort::Name(level)) => Some(level),
        Some(ClaudeEffort::Tokens(count)) => Some(
            ProviderToken::new(count.to_string())
                .map_err(|failure| load_failure(provider, &failure.to_string()))?,
        ),
        None => None,
    };
    let declarations: Option<Vec<HelperServer>> = read
        .mcp_servers
        .filter(|_| !plugin)
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| {
            // Inline server declarations can contain credentials.
            tracing::debug!(category = ?error.classify(), "Invalid agent server declarations");
            load_failure(
                provider,
                "The agent's mcpServers must be a list of names or server definitions.",
            )
        })?;
    let has_inline_servers = declarations.as_ref().is_some_and(|rows| {
        rows.iter()
            .any(|row| matches!(row, HelperServer::Inline(_)))
    });
    let servers = declarations.map(|rows| {
        rows.into_iter()
            .filter_map(|row| match row {
                HelperServer::Named(name) => Some(name),
                HelperServer::Inline(_) => None,
            })
            .collect()
    });
    let hooks: Option<AgentHooks> = read
        .hooks
        .filter(|_| !plugin)
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| {
            tracing::debug!(category = ?error.classify(), "Invalid agent hooks");
            load_failure(provider, "The agent's hooks are invalid.")
        })?;
    AgentFileRecord {
        native: Some(NativeAgentOptions {
            access: AgentNativeAccess {
                provider_name: provider.clone(),
                disallowed_tools,
                max_turns: read.max_turns,
            },
            explicit_inherit: read.model.as_ref().is_some_and(|model| {
                model.as_str() == sidekicks_contracts::agent::definition::binding::INHERIT_MODEL
            }),
            servers,
            has_inline_servers,
            behavior: read.behavior,
        }),
        name: read.name,
        description: read.description,
        icon: None,
        accent_hue: None,
        bindings: super::native_binding(provider, read.model, effort),
        instructions: front_matter.body.to_owned(),
        goal: None,
        tool_allowlist,
        turn_cap: None,
        hooks,
        memory_scope: read.memory,
    }
    .checked_text()
    .map_err(|failure| load_failure(provider, &failure.to_string()))
}

/// The caller has confirmed the selected file revision. Never keep commands, headers
/// or environment values in the definition table, portable file or session snapshot.
pub(in crate::definition) fn scoped_servers(text: &str) -> Option<Vec<HelperServer>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Declarations {
        mcp_servers: Vec<HelperServer>,
    }
    let front = split_front_matter(text).ok()??;
    let read: Declarations = read_front_matter(front.yaml).ok()?;
    Some(read.mcp_servers)
}

/// Render only the edited keys from the exact text the registry selected.
pub(in crate::definition) fn edit_claude_agent_file(
    file_path: &Path,
    text: &str,
    change: &AgentFileChange,
) -> Result<String, AgentFileWriteError> {
    let record_failure = |failure: serde_json::Error| AgentFileWriteError::new(file_path, failure);
    let mut edits = Vec::new();
    if let Some(name) = &change.name {
        edits.push(set_text("name", name.as_str()));
    }
    if let Some(description) = &change.description {
        edits.push(set_text("description", description));
    }
    if let KeyChange::Replace(model) = &change.model {
        edits.push(match model {
            Some(model) => set_text("model", model.as_str()),
            None => FrontMatterEdit::Remove { key: "model" },
        });
    }
    if let KeyChange::Replace(effort) = &change.effort {
        edits.push(match effort {
            Some(effort) => set_text("effort", effort.as_str()),
            None => FrontMatterEdit::Remove { key: "effort" },
        });
    }
    if let KeyChange::Replace(tools) = &change.tool_allowlist {
        edits.push(match tools {
            Some(tools) => FrontMatterEdit::Set {
                key: "tools",
                value: tool_list_value(tools),
            },
            None => FrontMatterEdit::Remove { key: "tools" },
        });
    }
    if let KeyChange::Replace(hooks) = &change.hooks {
        edits.push(match hooks {
            Some(hooks) => FrontMatterEdit::Set {
                key: "hooks",
                value: serde_json::to_value(hooks).map_err(record_failure)?,
            },
            None => FrontMatterEdit::Remove { key: "hooks" },
        });
    }
    if let KeyChange::Replace(memory) = &change.memory_scope {
        edits.push(match memory {
            Some(memory) => FrontMatterEdit::Set {
                key: "memory",
                value: serde_json::to_value(memory).map_err(record_failure)?,
            },
            None => FrontMatterEdit::Remove { key: "memory" },
        });
    }
    sidekicks_std::yaml::edit_front_matter(text, &edits, change.instructions.as_deref())
        .map_err(|failure| AgentFileWriteError::new(file_path, failure))
}

fn set_text<'key>(key: &'key str, value: &str) -> FrontMatterEdit<'key> {
    FrontMatterEdit::Set {
        key,
        value: serde_json::Value::String(value.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use sidekicks_contracts::provider::id::ProviderId;

    use super::{edit_claude_agent_file, read_claude_agent_file};
    use crate::definition::file::AgentFileChange;

    fn claude() -> ProviderId {
        ProviderId::new("claude".to_owned()).expect("a provider id")
    }

    #[test]
    fn reads_the_native_turn_limit_without_installing_a_permission_mode() {
        let file = concat!(
            "---\n",
            "name: reviewer\n",
            "description: Reviews a change.\n",
            "permissionMode: plan\n",
            "maxTurns: 7\n",
            "model: opus\n",
            "---\n",
            "Review the change.\n",
        );
        let record = read_claude_agent_file(file, &claude(), false).expect("the file reads");
        assert_eq!(
            record
                .native
                .as_ref()
                .and_then(|native| native.access.max_turns),
            sidekicks_contracts::wire::integer::SafeInt::<1>::new(7)
        );
        assert_eq!(
            record.turn_cap, None,
            "maxTurns is Claude Code's own and never the cap"
        );
        assert_eq!(record.instructions, "Review the change.\n");
        assert_eq!(record.bindings.default.provider_name(), Some(&claude()));
    }

    #[test]
    fn broken_front_matter_fails_on_its_provider_alone() {
        let failure = read_claude_agent_file("---\nname: [reviewer\n---\nBody\n", &claude(), false)
            .expect_err("a broken front matter does not read");
        assert_eq!(
            failure.provider,
            claude(),
            "the failure is the file's provider's alone"
        );
    }

    #[test]
    fn round_trip_keeps_an_unknown_key_and_comments() {
        let path = std::path::Path::new("reviewer.md");
        let written = concat!(
            "---\n",
            "# Kept for the team.\n",
            "name: reviewer\n",
            "description: Reviews a change.\n",
            "color: purple # kept\n",
            "model: opus\n",
            "---\n",
            "Review the change.\n",
        );
        let change = AgentFileChange {
            description: Some("Reviews a pull request.".to_owned()),
            ..AgentFileChange::default()
        };
        let edited = edit_claude_agent_file(path, written, &change).expect("the file edits");
        assert_eq!(
            edited,
            written.replace("Reviews a change.", "Reviews a pull request."),
            "only the changed key differs"
        );
        let record =
            read_claude_agent_file(&edited, &claude(), false).expect("the edited file reads");
        assert_eq!(record.description, "Reviews a pull request.");
    }
}
