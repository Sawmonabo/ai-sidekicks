//! Codex's TOML role file: the keys Codex's role loader reads, `name`, `description`,
//! `developer_instructions`, `model` and `model_reasoning_effort`. The hooks, the memory scope and
//! the tools have no place in it and live only in the record beside it; every other key is kept as
//! written.

use std::path::Path;
use std::str::FromStr;

use serde::Deserialize;
use sidekicks_contracts::agent::definition::binding::{
    AgentListedBindings, AgentListedProviderBinding, ProviderToken, SupportedListedBinding,
};
use sidekicks_contracts::agent::definition::{ProviderLoadError, ToolName};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_std::file::atomic_write::rewrite_file_in_place;
use toml_edit::{DocumentMut, Item, Value};

use super::{
    AgentFileChange, AgentFileRecord, AgentFileWriteError, NEW_AGENT_FILE_MODE, load_failure,
    read_agent_file,
};

// The role file's keys this reader takes; `name` may be left to the file's name.
#[derive(Deserialize)]
struct CodexRoleFile {
    #[serde(default)]
    name: Option<ToolName>,
    description: String,
    developer_instructions: String,
    #[serde(default)]
    model: Option<ProviderToken>,
    #[serde(default)]
    model_reasoning_effort: Option<ProviderToken>,
}

/// Reads a Codex role file's text into the record, named `file_name` where the file names no
/// agent; any failure, a missing `description` among them, is `provider`'s load failure alone.
pub fn read_codex_role_file(
    text: &str,
    file_name: &ToolName,
    provider: &ProviderId,
) -> Result<AgentFileRecord, ProviderLoadError> {
    let read: CodexRoleFile = toml_edit::de::from_str(text)
        .map_err(|failure| load_failure(provider, &failure.to_string()))?;
    let bindings = read.model.map(|model_id| AgentListedBindings {
        default: AgentListedProviderBinding::Supported(SupportedListedBinding {
            provider_name: provider.clone(),
            unsupported_provider_name: None,
            model_id,
            provider_account_id: None,
            effort: read.model_reasoning_effort,
            output_speed: None,
            options: None,
            larger_window: None,
        }),
        overrides: Vec::new(),
    });
    Ok(AgentFileRecord {
        name: read.name.unwrap_or_else(|| file_name.clone()),
        description: read.description,
        icon: None,
        accent_hue: None,
        bindings,
        instructions: read.developer_instructions,
        goal: None,
        tool_allowlist: None,
        turn_cap: None,
        hooks: None,
        memory_scope: None,
    })
}

/// Edits a Codex role file in place, through any link to it: only the keys `change` names that a
/// role file holds; a change to the tools, the hooks or the memory scope writes nothing here.
pub async fn edit_codex_role_file(
    file_path: &Path,
    change: &AgentFileChange,
) -> Result<(), AgentFileWriteError> {
    let text = read_agent_file(file_path).await?;
    let mut document =
        DocumentMut::from_str(&text).map_err(|failure| AgentFileWriteError::RoleFile {
            path: file_path.to_path_buf(),
            failure,
        })?;
    if let Some(name) = &change.name {
        set_text(&mut document, "name", name.as_str());
    }
    if let Some(description) = &change.description {
        set_text(&mut document, "description", description);
    }
    if let Some(instructions) = &change.instructions {
        set_text(&mut document, "developer_instructions", instructions);
    }
    set_or_remove(&mut document, "model", change.model.as_ref());
    set_or_remove(
        &mut document,
        "model_reasoning_effort",
        change.effort.as_ref(),
    );
    rewrite_file_in_place(file_path, document.to_string(), NEW_AGENT_FILE_MODE).await?;
    Ok(())
}

// Sets `key` to `text` where the key already sits, keeping the spacing and comment around its
// value, or adds it at the end.
fn set_text(document: &mut DocumentMut, key: &str, text: &str) {
    let mut value = Value::from(text);
    match document.get_mut(key) {
        Some(item) => {
            if let Some(existing) = item.as_value() {
                *value.decor_mut() = existing.decor().clone();
            }
            *item = Item::Value(value);
        }
        None => {
            document.insert(key, Item::Value(value));
        }
    }
}

fn set_or_remove(document: &mut DocumentMut, key: &str, change: Option<&Option<ProviderToken>>) {
    match change {
        None => {}
        Some(Some(value)) => set_text(document, key, value.as_str()),
        Some(None) => {
            document.remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use sidekicks_contracts::agent::definition::ToolName;
    use sidekicks_contracts::provider::id::ProviderId;

    use super::{edit_codex_role_file, read_codex_role_file};
    use crate::definition::file::AgentFileChange;

    fn codex() -> ProviderId {
        ProviderId::new("codex".to_owned()).expect("a provider id")
    }

    fn reviewer() -> ToolName {
        ToolName::new("reviewer".to_owned()).expect("a tool name")
    }

    #[test]
    fn missing_description_fails_on_codex_alone() {
        let failure = read_codex_role_file(
            "name = \"reviewer\"\ndeveloper_instructions = \"Review the change.\"\n",
            &reviewer(),
            &codex(),
        )
        .expect_err("a role file with no description does not read");
        assert_eq!(failure.provider, codex(), "the failure is Codex's alone");
    }

    #[tokio::test]
    async fn round_trip_keeps_an_unknown_key_and_comments() {
        let folder = tempfile::tempdir().expect("a scratch folder");
        let path = folder.path().join("reviewer.toml");
        let written = concat!(
            "# Kept for the team.\n",
            "name = \"reviewer\"\n",
            "description = \"Reviews a change.\"\n",
            "developer_instructions = \"Review the change.\"\n",
            "sandbox_mode = \"read-only\" # kept\n",
        );
        tokio::fs::write(&path, written)
            .await
            .expect("the file writes");
        let change = AgentFileChange {
            description: Some("Reviews a pull request.".to_owned()),
            ..AgentFileChange::default()
        };
        edit_codex_role_file(&path, &change)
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
        let record =
            read_codex_role_file(&edited, &reviewer(), &codex()).expect("the edited file reads");
        assert_eq!(record.description, "Reviews a pull request.");
    }
}
