//! The import copies each project memory folder under the name Claude Code gave it. Agents'
//! notes go into the daemon's shared agent-memory folder.

use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::account::{MemoryImportStore, MemoryImportTarget};
use sidekicks_provider::wsl::GuestHome;

use crate::account::ClaudeAccountLegs;
use crate::plugins::command::guest_plugin_folder;
use crate::spawn::environment::claude_config_folder;

// The folder of a Claude Code home that holds one folder per project.
const PROJECTS_FOLDER: &str = "projects";

// A project folder's memory, which Claude Code keeps beside the project's conversations.
const PROJECT_MEMORY_FOLDER: &str = "memory";

// The person's own folder of each agent's notes kept across projects.
const AGENT_MEMORY_FOLDER: &str = "agent-memory";

/// Resolve the personal profile once. The selected installation enumerates the
/// projects locally so names stay in the provider's file-system spelling.
pub(super) fn claude_memory_import_stores(
    legs: &ClaudeAccountLegs,
    guest: Option<&GuestHome>,
) -> Vec<MemoryImportStore> {
    let profile = match guest {
        Some(guest) => guest_plugin_folder(guest),
        None => {
            let environment = legs.sources.0.base_environment.snapshot();
            let Some(folder) = claude_config_folder(&environment, PathRules::NATIVE) else {
                return Vec::new();
            };
            folder
        }
    };
    vec![
        MemoryImportStore {
            profile: profile.clone(),
            folder: PROJECTS_FOLDER.to_owned(),
            target: MemoryImportTarget::Projects {
                memory: PROJECT_MEMORY_FOLDER.to_owned(),
            },
        },
        MemoryImportStore {
            profile,
            folder: AGENT_MEMORY_FOLDER.to_owned(),
            target: MemoryImportTarget::AgentNotes,
        },
    ]
}

#[cfg(test)]
mod tests;
