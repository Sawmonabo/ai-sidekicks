//! The import copies each project memory folder under the name Claude Code gave it. Agents'
//! notes go into the daemon's shared agent-memory folder.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::account::MemoryImportStore;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_store::data_folder::agent_memory_folder;

use crate::account::ClaudeAccountLegs;
use crate::plugins::command::guest_plugin_folder;
use crate::session::person_files::provider_path;
use crate::spawn::environment::claude_config_folder;

// The folder of a Claude Code home that holds one folder per project.
const PROJECTS_FOLDER: &str = "projects";

// A project folder's memory, which Claude Code keeps beside the project's conversations.
const PROJECT_MEMORY_FOLDER: &str = "memory";

// The person's own folder of each agent's notes kept across projects.
const AGENT_MEMORY_FOLDER: &str = "agent-memory";

/// The person's own Claude Code memory stores, in the configuration folder their environment
/// names, and where each lands for the account whose home is `home`. Blocks on the file system.
/// Fails when the person's projects folder cannot be listed.
pub(super) fn claude_memory_import_stores(
    legs: &ClaudeAccountLegs,
    home: &Path,
    guest: Option<&GuestHome>,
) -> io::Result<Vec<MemoryImportStore>> {
    let (own_folder, account, data) = match guest {
        Some(guest) => (
            guest.host_path(&guest_plugin_folder(guest)),
            guest.host_path(home),
            guest.host_path(&guest.mounted_data),
        ),
        None => {
            let sources = &legs.sources.0;
            let Some(folder) =
                claude_config_folder(&sources.base_environment.snapshot(), PathRules::NATIVE)
            else {
                return Ok(Vec::new());
            };
            (folder, home.to_owned(), sources.data_folder.clone())
        }
    };
    // Enumerate through the share and pass the provider's original names to the copy operation.
    let path = |path: PathBuf| {
        if guest.is_some() {
            provider_path(&path)
        } else {
            path
        }
    };
    let mut stores = Vec::new();
    match fs::read_dir(own_folder.join(PROJECTS_FOLDER)) {
        Ok(projects) => {
            for project in projects {
                let project = project?;
                if project.file_type()?.is_dir() {
                    stores.push(MemoryImportStore {
                        source: path(project.path().join(PROJECT_MEMORY_FOLDER)),
                        destinations: vec![path(
                            account
                                .join(PROJECTS_FOLDER)
                                .join(project.file_name())
                                .join(PROJECT_MEMORY_FOLDER),
                        )],
                    });
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    stores.push(MemoryImportStore {
        source: path(own_folder.join(AGENT_MEMORY_FOLDER)),
        destinations: vec![path(agent_memory_folder(&data))],
    });
    Ok(stores)
}

#[cfg(test)]
mod tests;
