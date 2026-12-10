//! Claude Code's Markdown agent file: front matter with the keys Claude Code reads for an agent,
//! the body its instructions. `permissionMode` and `maxTurns` are Claude Code's own and stay in
//! the file unread, since a definition carries no level and the daemon holds the turn cap; every
//! other key the reader does not name is kept as written.

use std::path::Path;

use serde::Deserialize;
use sidekicks_contracts::agent::definition::binding::{
    AgentListedBindings, AgentListedProviderBinding, ProviderToken, SupportedListedBinding,
};
use sidekicks_contracts::agent::definition::{
    AgentHooks, AgentMemoryScope, ProviderLoadError, ToolName,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_std::file::atomic_write::rewrite_file_in_place;
use sidekicks_std::yaml::{FrontMatterEdit, read_front_matter, split_front_matter};

use super::{
    AgentFileChange, AgentFileRecord, AgentFileWriteError, NEW_AGENT_FILE_MODE, load_failure,
    read_agent_file, tool_list_value,
};

// The front matter keys this reader takes; Claude Code's other keys are left to it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeAgentFrontMatter {
    name: ToolName,
    description: String,
    #[serde(default)]
    tools: Option<ClaudeToolList>,
    #[serde(default)]
    model: Option<ProviderToken>,
    #[serde(default)]
    effort: Option<ProviderToken>,
    #[serde(default)]
    hooks: Option<AgentHooks>,
    #[serde(default)]
    memory: Option<AgentMemoryScope>,
}

// A tool list as an agent file writes it: one comma-separated line or a YAML list.
#[derive(Deserialize)]
#[serde(untagged)]
enum ClaudeToolList {
    List(Vec<ToolName>),
    Line(String),
}

/// Reads a Claude Code agent file's text into the record; any failure is `provider`'s load failure
/// alone.
pub fn read_claude_agent_file(
    text: &str,
    provider: &ProviderId,
) -> Result<AgentFileRecord, ProviderLoadError> {
    let front_matter = split_front_matter(text)
        .map_err(|failure| load_failure(provider, &failure.to_string()))?
        .ok_or_else(|| load_failure(provider, "The file has no front matter"))?;
    let read: ClaudeAgentFrontMatter = read_front_matter(front_matter.yaml)
        .map_err(|failure| load_failure(provider, &failure.to_string()))?;
    let tool_allowlist = match read.tools {
        None => None,
        Some(ClaudeToolList::List(tools)) => Some(tools),
        Some(ClaudeToolList::Line(line)) => Some(
            line.split(',')
                .map(str::trim)
                .filter(|tool| !tool.is_empty())
                .map(|tool| {
                    ToolName::new(tool.to_owned())
                        .map_err(|failure| load_failure(provider, &failure.to_string()))
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
    };
    // `inherit` is Claude Code's word for the lead's model, the same as naming none.
    let model = read.model.filter(|model| model.as_str() != "inherit");
    let bindings = model.map(|model_id| AgentListedBindings {
        default: AgentListedProviderBinding::Supported(SupportedListedBinding {
            provider_name: provider.clone(),
            unsupported_provider_name: None,
            model_id,
            provider_account_id: None,
            effort: read.effort,
            output_speed: None,
            options: None,
            larger_window: None,
        }),
        overrides: Vec::new(),
    });
    Ok(AgentFileRecord {
        name: read.name,
        description: read.description,
        icon: None,
        accent_hue: None,
        bindings,
        instructions: front_matter.body.to_owned(),
        goal: None,
        tool_allowlist,
        turn_cap: None,
        hooks: read.hooks,
        memory_scope: read.memory,
    })
}

/// Edits a Claude Code agent file in place, through any link to it: only the keys `change` names,
/// each under Claude Code's own key, and the body where the instructions change.
pub async fn edit_claude_agent_file(
    file_path: &Path,
    change: &AgentFileChange,
) -> Result<(), AgentFileWriteError> {
    let text = read_agent_file(file_path).await?;
    let record_failure = |failure: serde_json::Error| AgentFileWriteError::Record {
        path: file_path.to_path_buf(),
        failure,
    };
    let mut edits = Vec::new();
    if let Some(name) = &change.name {
        edits.push(set_text("name", name.as_str()));
    }
    if let Some(description) = &change.description {
        edits.push(set_text("description", description));
    }
    if let Some(model) = &change.model {
        edits.push(match model {
            Some(model) => set_text("model", model.as_str()),
            None => FrontMatterEdit::Remove { key: "model" },
        });
    }
    if let Some(effort) = &change.effort {
        edits.push(match effort {
            Some(effort) => set_text("effort", effort.as_str()),
            None => FrontMatterEdit::Remove { key: "effort" },
        });
    }
    if let Some(tools) = &change.tool_allowlist {
        edits.push(match tools {
            Some(tools) => FrontMatterEdit::Set {
                key: "tools",
                value: tool_list_value(tools),
            },
            None => FrontMatterEdit::Remove { key: "tools" },
        });
    }
    if let Some(hooks) = &change.hooks {
        edits.push(match hooks {
            Some(hooks) => FrontMatterEdit::Set {
                key: "hooks",
                value: serde_json::to_value(hooks).map_err(record_failure)?,
            },
            None => FrontMatterEdit::Remove { key: "hooks" },
        });
    }
    if let Some(memory) = &change.memory_scope {
        edits.push(match memory {
            Some(memory) => FrontMatterEdit::Set {
                key: "memory",
                value: serde_json::to_value(memory).map_err(record_failure)?,
            },
            None => FrontMatterEdit::Remove { key: "memory" },
        });
    }
    let edited =
        sidekicks_std::yaml::edit_front_matter(&text, &edits, change.instructions.as_deref())
            .map_err(|failure| AgentFileWriteError::FrontMatter {
                path: file_path.to_path_buf(),
                failure,
            })?;
    rewrite_file_in_place(file_path, edited, NEW_AGENT_FILE_MODE).await?;
    Ok(())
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
    fn reads_neither_permission_mode_nor_max_turns_into_the_record() {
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
        let record = read_claude_agent_file(file, &claude()).expect("the file reads");
        assert_eq!(
            record.turn_cap, None,
            "maxTurns is Claude Code's own and never the cap"
        );
        assert_eq!(record.instructions, "Review the change.\n");
        let bindings = record.bindings.expect("the file names a model");
        assert_eq!(bindings.default.provider_name(), Some(&claude()));
    }

    #[test]
    fn broken_front_matter_fails_on_its_provider_alone() {
        let failure = read_claude_agent_file("---\nname: [reviewer\n---\nBody\n", &claude())
            .expect_err("a broken front matter does not read");
        assert_eq!(
            failure.provider,
            claude(),
            "the failure is the file's provider's alone"
        );
    }

    #[tokio::test]
    async fn round_trip_keeps_an_unknown_key_and_comments() {
        let folder = tempfile::tempdir().expect("a scratch folder");
        let path = folder.path().join("reviewer.md");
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
        tokio::fs::write(&path, written)
            .await
            .expect("the file writes");
        let change = AgentFileChange {
            description: Some("Reviews a pull request.".to_owned()),
            ..AgentFileChange::default()
        };
        edit_claude_agent_file(&path, &change)
            .await
            .expect("the file edits");
        let edited = tokio::fs::read_to_string(&path)
            .await
            .expect("the file reads");
        assert_eq!(
            edited,
            written.replace("Reviews a change.", "Reviews a pull request."),
            "only the changed key differs"
        );
        let record = read_claude_agent_file(&edited, &claude()).expect("the edited file reads");
        assert_eq!(record.description, "Reviews a pull request.");
    }
}
