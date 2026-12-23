//! This product's own Markdown agent file under `.ai-sidekicks/agents/`: the whole record in its
//! front matter, every binding included, and the instructions as its body. A project's file never
//! holds an account, which the record beside it keeps.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::definition::binding::{
    AgentListedBindings, AgentListedProviderBinding, ProviderToken, SupportedListedBinding,
    UnsupportedListedBinding,
};
use sidekicks_contracts::agent::definition::{
    AgentAccentHue, AgentDefinitionScope, AgentHooks, AgentMemoryScope, ProviderLoadError, ToolName,
};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_std::file::atomic_write::write_file_atomically;
use sidekicks_std::yaml::{
    FrontMatterEdit, edit_front_matter, parse_strict_data, split_front_matter,
};

use super::{AgentFileRecord, AgentFileWriteError, NEW_AGENT_FILE_MODE, load_failure};

/// The folder, under the home folder or a project, that holds this product's own agent files.
const OWN_AGENTS_FOLDER: [&str; 2] = [".ai-sidekicks", "agents"];

/// An empty front matter, the start a new file's keys are written into.
const EMPTY_FRONT_MATTER: &str = "---\n---\n";

// The front matter of this product's own file: the record but its instructions, which are the
// body, and its daemon-kept ids and times.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OwnFrontMatter {
    name: ToolName,
    description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    icon: Option<NonEmptyText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accent_hue: Option<AgentAccentHue>,
    bindings: OwnBindings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    goal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_allowlist: Option<Vec<ToolName>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_cap: Option<SafeInt<1>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hooks: Option<AgentHooks>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_scope: Option<AgentMemoryScope>,
}

// Every binding the file holds, each naming its provider as text, so one this app does not run
// is kept as the file gave it.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OwnBindings {
    default: OwnBinding,
    #[serde(default)]
    overrides: Vec<OwnBinding>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OwnBinding {
    provider_name: ProviderToken,
    model_id: ProviderToken,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    larger_window: Option<SafeInt<1>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_account_id: Option<ProviderAccountId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort: Option<ProviderToken>,
}

// The front matter keys this file's writer owns, each written or taken out on every save.
const OWN_KEYS: [&str; 10] = [
    "name",
    "description",
    "icon",
    "accentHue",
    "bindings",
    "goal",
    "toolAllowlist",
    "turnCap",
    "hooks",
    "memoryScope",
];

/// The product's agent folder in a home or project.
pub fn own_agent_folder(scope_root: &Path) -> PathBuf {
    let mut path = scope_root.to_path_buf();
    path.extend(OWN_AGENTS_FOLDER);
    path
}

/// Reads this product's own agent file's text into the record. A binding naming a provider not in
/// `running_providers` is kept under the name the file gave. A failure fails the file on every
/// provider in `running_providers`, since none can load it.
pub fn read_own_agent_file(
    text: &str,
    running_providers: &[ProviderId],
) -> Result<AgentFileRecord, Vec<ProviderLoadError>> {
    let fail_everywhere = |reason: String| {
        running_providers
            .iter()
            .map(|provider| load_failure(provider, &reason))
            .collect::<Vec<_>>()
    };
    let front_matter = split_front_matter(text)
        .map_err(|failure| fail_everywhere(failure.to_string()))?
        .ok_or_else(|| fail_everywhere("The file has no front matter".to_owned()))?;
    let read: OwnFrontMatter = parse_strict_data(front_matter.yaml)
        .map_err(|failure| fail_everywhere(failure.to_string()))?;
    let listed = |binding: OwnBinding| listed_binding(binding, running_providers);
    let bindings = AgentListedBindings {
        default: listed(read.bindings.default),
        overrides: read.bindings.overrides.into_iter().map(listed).collect(),
    };
    garde::Validate::validate(&bindings).map_err(|error| fail_everywhere(error.to_string()))?;
    Ok(AgentFileRecord {
        name: read.name,
        description: read.description,
        icon: read.icon,
        accent_hue: read.accent_hue,
        bindings,
        instructions: front_matter.body.to_owned(),
        goal: read.goal,
        tool_allowlist: read.tool_allowlist,
        turn_cap: read.turn_cap,
        hooks: read.hooks,
        memory_scope: read.memory_scope,
    })
}

/// Writes `record` whole into this product's own file at `file_path`, making its folder: every key
/// the record holds is written and every one it lacks taken out, while a key or comment the person
/// added stays. At a project's scope no binding carries its account.
pub async fn write_own_agent_file(
    file_path: &Path,
    record: &AgentFileRecord,
    scope: AgentDefinitionScope,
) -> Result<(), AgentFileWriteError> {
    let read_failure = |failure: io::Error| AgentFileWriteError::Read {
        path: file_path.to_path_buf(),
        failure,
    };
    let existing = match tokio::fs::read_to_string(file_path).await {
        Ok(text) => match split_front_matter(&text) {
            Ok(Some(_)) => text,
            Ok(None) => EMPTY_FRONT_MATTER.to_owned(),
            Err(failure) => {
                return Err(AgentFileWriteError::FrontMatter {
                    path: file_path.to_path_buf(),
                    failure: failure.into(),
                });
            }
        },
        Err(failure) if failure.kind() == io::ErrorKind::NotFound => EMPTY_FRONT_MATTER.to_owned(),
        Err(failure) => return Err(read_failure(failure)),
    };
    let text = render_file(file_path, record, scope, &existing)?;
    if let Some(folder) = file_path.parent() {
        tokio::fs::create_dir_all(folder).await.map_err(|failure| {
            AgentFileWriteError::CreateFolder {
                path: folder.to_path_buf(),
                failure,
            }
        })?;
    }
    write_file_atomically(file_path, text, NEW_AGENT_FILE_MODE).await?;
    Ok(())
}

/// Renders a complete new file without reading an existing target.
pub(in crate::definition) fn new_file(
    path: &Path,
    record: &AgentFileRecord,
    scope: AgentDefinitionScope,
) -> Result<String, AgentFileWriteError> {
    render_file(path, record, scope, EMPTY_FRONT_MATTER)
}

fn render_file(
    file_path: &Path,
    record: &AgentFileRecord,
    scope: AgentDefinitionScope,
    existing: &str,
) -> Result<String, AgentFileWriteError> {
    let record_failure = |failure: serde_json::Error| AgentFileWriteError::Record {
        path: file_path.to_path_buf(),
        failure,
    };
    let bindings = &record.bindings;
    let keeps_account = scope == AgentDefinitionScope::Global;
    let front_matter = OwnFrontMatter {
        name: record.name.clone(),
        description: record.description.clone(),
        icon: record.icon.clone(),
        accent_hue: record.accent_hue,
        bindings: OwnBindings {
            default: own_binding(&bindings.default, keeps_account),
            overrides: bindings
                .overrides
                .iter()
                .map(|binding| own_binding(binding, keeps_account))
                .collect(),
        },
        goal: record.goal.clone(),
        tool_allowlist: record.tool_allowlist.clone(),
        turn_cap: record.turn_cap,
        hooks: record.hooks.clone(),
        memory_scope: record.memory_scope,
    };
    let mut members: serde_json::Map<String, serde_json::Value> =
        serde_json::to_value(&front_matter)
            .and_then(serde_json::from_value)
            .map_err(record_failure)?;
    let edits: Vec<FrontMatterEdit<'_>> = OWN_KEYS
        .iter()
        .map(|&key| match members.remove(key) {
            Some(value) => FrontMatterEdit::Set { key, value },
            None => FrontMatterEdit::Remove { key },
        })
        .collect();
    edit_front_matter(existing, &edits, Some(&record.instructions)).map_err(|failure| {
        AgentFileWriteError::FrontMatter {
            path: file_path.to_path_buf(),
            failure,
        }
    })
}

fn listed_binding(
    binding: OwnBinding,
    running_providers: &[ProviderId],
) -> AgentListedProviderBinding {
    let running = running_providers
        .iter()
        .find(|provider| provider.as_str() == binding.provider_name.as_str());
    match running {
        Some(provider) => AgentListedProviderBinding::Supported(SupportedListedBinding {
            provider_name: provider.clone(),
            unsupported_provider_name: None,
            model_id: binding.model_id,
            provider_account_id: binding.provider_account_id,
            effort: binding.effort,
            output_speed: None,
            options: None,
            larger_window: binding.larger_window,
        }),
        None => AgentListedProviderBinding::Unsupported(UnsupportedListedBinding {
            provider_name: None,
            unsupported_provider_name: binding.provider_name,
            model_id: binding.model_id,
            provider_account_id: binding.provider_account_id,
            effort: binding.effort,
            output_speed: None,
            options: None,
            larger_window: binding.larger_window,
        }),
    }
}

fn own_binding(binding: &AgentListedProviderBinding, keeps_account: bool) -> OwnBinding {
    let (provider_name, model_id, larger_window, provider_account_id, effort) = match binding {
        AgentListedProviderBinding::Supported(binding) => (
            ProviderToken::new(binding.provider_name.as_str().to_owned())
                .expect("a provider id is a provider token"),
            &binding.model_id,
            binding.larger_window,
            &binding.provider_account_id,
            &binding.effort,
        ),
        AgentListedProviderBinding::Unsupported(binding) => (
            binding.unsupported_provider_name.clone(),
            &binding.model_id,
            binding.larger_window,
            &binding.provider_account_id,
            &binding.effort,
        ),
    };
    OwnBinding {
        provider_name,
        model_id: model_id.clone(),
        larger_window,
        provider_account_id: provider_account_id.clone().filter(|_| keeps_account),
        effort: effort.clone(),
    }
}

#[cfg(test)]
mod tests {
    use sidekicks_contracts::agent::definition::AgentDefinitionScope;
    use sidekicks_contracts::provider::id::ProviderId;

    use super::{read_own_agent_file, write_own_agent_file};

    fn running() -> Vec<ProviderId> {
        vec![ProviderId::new("claude".to_owned()).expect("a provider id")]
    }

    const OWN_FILE: &str = concat!(
        "---\n",
        "# Kept for the team.\n",
        "name: reviewer\n",
        "description: Reviews a change.\n",
        "team: platform # kept\n",
        "bindings:\n",
        "  default:\n",
        "    providerName: claude\n",
        "    modelId: opus\n",
        "    providerAccountId: account-1\n",
        "  overrides:\n",
        "    - providerName: gemini\n",
        "      modelId: pro\n",
        "      providerAccountId: account-2\n",
        "---\n",
        "Review the change.\n",
    );

    #[tokio::test]
    async fn round_trip_keeps_an_unknown_key_and_comments() {
        let folder = tempfile::tempdir().expect("a scratch folder");
        let path = folder.path().join("reviewer.md");
        tokio::fs::write(&path, OWN_FILE)
            .await
            .expect("the file writes");
        let mut record = read_own_agent_file(OWN_FILE, &running()).expect("the file reads");
        assert_eq!(
            record.bindings.overrides[0].provider_name(),
            None,
            "a provider this app does not run is kept with no provider"
        );
        record.description = "Reviews a pull request.".to_owned();
        write_own_agent_file(&path, &record, AgentDefinitionScope::Global)
            .await
            .expect("the file writes");
        let written = tokio::fs::read_to_string(&path)
            .await
            .expect("the file reads");
        assert!(
            written.starts_with("---\n# Kept for the team.\n"),
            "{written}"
        );
        assert!(written.contains("team: platform # kept\n"), "{written}");
        assert!(written.ends_with("---\nReview the change.\n"), "{written}");
        let reread = read_own_agent_file(&written, &running()).expect("the written file reads");
        assert_eq!(reread, record, "the file reads back as the record written");
    }

    #[tokio::test]
    async fn project_file_saved_with_an_account_holds_none() {
        let folder = tempfile::tempdir().expect("a scratch folder");
        let path = folder.path().join("reviewer.md");
        let record = read_own_agent_file(OWN_FILE, &running()).expect("the file reads");
        write_own_agent_file(&path, &record, AgentDefinitionScope::Project)
            .await
            .expect("the file writes");
        let written = tokio::fs::read_to_string(&path)
            .await
            .expect("the file reads");
        assert!(!written.contains("providerAccountId"), "{written}");
        assert!(!written.contains("account-1"), "{written}");
        assert!(!written.contains("account-2"), "{written}");
    }
}
