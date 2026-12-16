//! The shared notes folder and the bounded index a saved agent receives with its instructions.

use std::io;
use std::path::{Path, PathBuf};

use super::store::DefinitionOrigin;
use sidekicks_contracts::agent::definition::{
    AgentMemoryScope, AgentResolvedConfiguration, ToolName,
};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::driver::agent_run::AgentSettings;
use sidekicks_provider::driver::agent_run::memory::AgentMemory;
use sidekicks_store::data_folder::agent_memory_folder;

/// Uses the role's packed spelling on every provider. Preserve a separate identity when a
/// lossy label or an unqualified name could otherwise reuse a packed role's folder.
pub(super) fn memory_name(origin: &DefinitionOrigin, name: &ToolName) -> NonEmptyText {
    let raw = name.as_str();
    let packed = super::pack::native_name(origin, raw);
    let ambiguous = match origin {
        DefinitionOrigin::Ours => !packed
            .rsplit(':')
            .next()
            .is_some_and(|slug| slug.eq_ignore_ascii_case(raw)),
        DefinitionOrigin::Provider(_) => {
            raw.starts_with(&format!("{}-", crate::session_pack::OWN_PLUGIN))
                || raw
                    .chars()
                    .any(|c| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'))
        }
        DefinitionOrigin::Plugin(plugin) => {
            plugin.as_str() == crate::session_pack::OWN_PLUGIN
                || packed
                    .chars()
                    .any(|c| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | ':'))
        }
    };
    let identifier = if ambiguous {
        let identity = match origin {
            DefinitionOrigin::Ours => format!("owned\0{raw}"),
            DefinitionOrigin::Provider(provider) => format!("provider\0{provider}\0{raw}"),
            DefinitionOrigin::Plugin(plugin) => format!("plugin\0{}\0{raw}", plugin.as_str()),
        };
        let digest = blake3::hash(identity.as_bytes()).to_hex();
        format!("{packed}--{}", &digest[..16])
    } else {
        packed
    };
    NonEmptyText::new(identifier).expect("a saved agent has a name")
}

/// Resolves the same memory folder for every provider. A project-scoped folder is relative
/// when a global definition is displayed before the person chooses a project.
pub(super) fn memory_folder(
    data_folder: &Path,
    working_folder: &Path,
    name: &NonEmptyText,
    scope: AgentMemoryScope,
) -> PathBuf {
    memory_root(data_folder, working_folder, scope).join(name.as_str().replace(
        |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_',
        "-",
    ))
}

/// The folder watched for changes to any agent's index in this scope.
pub(crate) fn memory_root(
    data_folder: &Path,
    working_folder: &Path,
    scope: AgentMemoryScope,
) -> PathBuf {
    match scope {
        AgentMemoryScope::User => agent_memory_folder(data_folder),
        AgentMemoryScope::Project => working_folder.join(".claude/agent-memory"),
        AgentMemoryScope::Local => working_folder.join(".claude/agent-memory-local"),
    }
}

/// Takes the settings from the start snapshot. Reads only the head of the memory index and
/// propagates filesystem errors other than a missing index.
pub async fn agent_settings(
    data_folder: &Path,
    working_folder: &Path,
    name: &ToolName,
    configuration: &AgentResolvedConfiguration,
    auto_memory: bool,
) -> io::Result<AgentSettings> {
    let mut memory = configuration.memory_scope.map(|scope| {
        AgentMemory::new(
            name.clone(),
            memory_folder(
                data_folder,
                working_folder,
                configuration
                    .memory_name
                    .as_ref()
                    .expect("the resolved memory scope has a captured role name"),
                scope,
            ),
            scope,
        )
    });
    if auto_memory && let Some(memory) = &mut memory {
        memory.enable().await?;
    }
    Ok(AgentSettings {
        hooks: configuration.hooks.clone(),
        turn_cap: configuration.turn_cap,
        tool_allowlist: configuration.tool_allowlist.clone(),
        instructions: configuration.instructions.clone(),
        memory,
    })
}

/// Resolves a helper's folder, adding the index only when the provider does not read it.
pub(super) async fn instructions(
    data_folder: &Path,
    working_folder: &Path,
    name: &ToolName,
    memory_name: &NonEmptyText,
    mut instructions: String,
    scope: Option<AgentMemoryScope>,
    native_memory: bool,
) -> io::Result<(String, Option<PathBuf>)> {
    let Some(scope) = scope else {
        return Ok((instructions, None));
    };
    let folder = memory_folder(data_folder, working_folder, memory_name, scope);
    if !native_memory {
        let mut memory = AgentMemory::new(name.clone(), folder.clone(), scope);
        memory.enable().await?;
        instructions = memory.with_instructions(&instructions).into_owned();
    }
    Ok((instructions, Some(folder)))
}
