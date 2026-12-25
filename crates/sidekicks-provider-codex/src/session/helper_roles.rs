//! The helpers a session's Codex conversation may start, as Codex's own role files: one file per
//! helper in the daemon's folder for the session, each a config layer Codex reads when the lead
//! starts that helper, and the conversation pointed at each file by name. The folder is rewritten
//! at every start and resume, and removed with the session's other daemon state.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::{
    LeftoverSweep, PathRules, create_file_atomically, create_private_folder,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::SubagentDefinition;
use sidekicks_std::file::atomic_write::write_file_atomically;

use crate::thread::settings::{ADDITIONAL_TOOL_SWITCHES, SHELL_TOOL_FEATURE_KEY};
use crate::tools::{CODEX_COMMAND_TOOL, CodexBuiltInAccess};

/// A role file is readable and writable by the person alone.
const ROLE_FILE_MODE: u32 = 0o600;

/// Commands stay available to earlier conversations until the session is removed.
const COMMANDS_FOLDER: &str = "commands";

/// One helper as the conversation's config names it: its role and the file that defines it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexHelperRole {
    /// The helper's name, which the lead's helper tool takes as the role.
    pub(crate) name: String,
    /// When the lead should hand work to it.
    pub(crate) description: String,
    // A guest sees the same files at a different mount point.
    host_folder: PathBuf,
    /// The role file's absolute path.
    pub(crate) config_file: PathBuf,
}

// One role file as Codex reads it: `name`, `description` and `developer_instructions` always,
// since Codex skips a role file without them, then the model and effort where set.
#[derive(Serialize)]
struct CodexRoleFile<'definition> {
    name: &'definition str,
    description: &'definition str,
    developer_instructions: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    features: BTreeMap<&'static str, bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'definition str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_reasoning_effort: Option<&'definition str>,
}

// One role file to write: its name in the session's folder and its TOML.
struct ComposedRoleFile {
    file_name: String,
    text: String,
}

/// Writes one role file per definition into the session's folder under `roles_folder`, private to
/// the person, and removes stale role files. Each file is replaced in one rename so a helper
/// starting meanwhile reads a whole file. Commands already in use survive the rewrite. A
/// blank prompt or description is written as given, for Codex to drop with its own warning; a
/// file-system failure fails as an internal driver error.
pub(crate) async fn write_codex_helper_roles(
    roles_folder: &Path,
    guest: Option<(&sidekicks_provider::wsl::GuestHome, &Path)>,
    session_id: SessionId,
    definitions: &[SubagentDefinition],
) -> Result<Vec<CodexHelperRole>, DriverError> {
    let files: Vec<ComposedRoleFile> = definitions
        .iter()
        .enumerate()
        .map(|(index, definition)| ComposedRoleFile {
            file_name: compose_role_file_name(index, &definition.name),
            text: compose_codex_role_file(definition),
        })
        .collect();
    let session_folder = roles_folder.join(session_id.to_string());
    let folder = session_folder.clone();
    if files.is_empty() {
        run_blocking(move || {
            if folder.try_exists()? {
                remove_stale_entries(&folder, &HashSet::new())?;
                if !folder.join(COMMANDS_FOLDER).try_exists()? {
                    std::fs::remove_dir(folder)?;
                }
            }
            Ok(())
        })
        .await?;
        return Ok(Vec::new());
    }
    run_blocking(move || create_private_folder(&folder)).await?;
    let mut file_names = Vec::with_capacity(files.len());
    for file in files {
        write_file_atomically(
            &session_folder.join(&file.file_name),
            file.text,
            ROLE_FILE_MODE,
        )
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
        file_names.push(file.file_name);
    }
    let kept: HashSet<String> = file_names.iter().cloned().collect();
    let folder = session_folder.clone();
    run_blocking(move || remove_stale_entries(&folder, &kept)).await?;
    let provider_folder = match guest {
        Some((guest, data)) => guest
            .mounted_path(data, &session_folder)
            .map_err(|error| DriverError::Internal(Box::new(error)))?,
        None => session_folder.clone(),
    };
    Ok(definitions
        .iter()
        .zip(file_names)
        .map(|(definition, file_name)| CodexHelperRole {
            name: definition.name.clone(),
            description: definition.description.clone(),
            host_folder: session_folder.clone(),
            config_file: provider_path(&provider_folder, &file_name, guest.is_some()),
        })
        .collect())
}

fn provider_path(folder: &Path, name: &str, guest: bool) -> PathBuf {
    let path = folder.join(name);
    if guest {
        PathRules::NATIVE.posix_form(&path).into()
    } else {
        path
    }
}

impl CodexHelperRole {
    /// Write the session's helper commands once per distinct definition. The path is part of
    /// the command Codex approves. A failed fork must leave the old command unchanged. Fails
    /// on a filesystem error or a collision with different contents.
    pub(crate) async fn save_commands(&self, bytes: Vec<u8>) -> Result<PathBuf, DriverError> {
        let digest = base16ct::lower::encode_string(&Sha256::digest(&bytes));
        let name = format!("{digest}.json");
        let folder = self.host_folder.join(COMMANDS_FOLDER);
        let path = folder.join(&name);
        run_blocking(move || {
            create_private_folder(&folder)?;
            match create_file_atomically(&path, &bytes, ROLE_FILE_MODE, LeftoverSweep::Unswept) {
                Ok(()) => Ok(()),
                Err(error)
                    if error.failure.kind() == io::ErrorKind::AlreadyExists
                        && error.removal_failure.is_none()
                        && std::fs::symlink_metadata(&path)?.is_file()
                        && std::fs::read(&path)? == bytes =>
                {
                    Ok(())
                }
                Err(error) => Err(io::Error::other(error)),
            }
        })
        .await?;
        let parent = self.config_file.parent().expect("a role file has a folder");
        Ok(provider_path(
            &parent.join(COMMANDS_FOLDER),
            &name,
            parent != self.host_folder,
        ))
    }
}

/// Removes the session's role files and their folder; a session that had none succeeds. A
/// file-system failure fails as an internal driver error.
pub(crate) async fn remove_codex_helper_roles(
    roles_folder: &Path,
    session_id: SessionId,
) -> Result<(), DriverError> {
    let session_folder = roles_folder.join(session_id.to_string());
    sidekicks_std::file::remove_tree_awaited(&session_folder)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))
}

// The role file's TOML for one helper.
fn compose_codex_role_file(definition: &SubagentDefinition) -> String {
    let mut developer_instructions = definition.prompt();
    let mut features = BTreeMap::new();
    if let Some(access) = CodexBuiltInAccess::for_helper(definition) {
        access.add_to_instructions(&mut developer_instructions);
        let shell = access
            .denies(CODEX_COMMAND_TOOL)
            .then_some(SHELL_TOOL_FEATURE_KEY);
        for key in ADDITIONAL_TOOL_SWITCHES.into_iter().chain(shell) {
            if let Some(feature) = key.strip_prefix("features.") {
                features.insert(feature, false);
            }
        }
    }
    let role_file = CodexRoleFile {
        name: &definition.name,
        description: &definition.description,
        developer_instructions,
        features,
        model: definition.model.as_ref().map(FreeFormText::as_str),
        model_reasoning_effort: definition.effort.as_ref().map(FreeFormText::as_str),
    };
    toml::to_string(&role_file).expect("the role settings serialize to TOML")
}

// The file's name: its place in the list keeps two names apart that differ only in characters a
// file name cannot hold, each of which becomes `-`.
fn compose_role_file_name(index: usize, helper_name: &str) -> String {
    let safe_name: String = helper_name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '-'
            }
        })
        .collect();
    format!("{}-{safe_name}.toml", index + 1)
}

// Only the role files and their temporary writes expire on a rewrite.
fn remove_stale_entries(folder: &Path, kept: &HashSet<String>) -> io::Result<()> {
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let is_kept = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name == COMMANDS_FOLDER || kept.contains(name));
        if !is_kept {
            sidekicks_platforms::remove_tree(&entry.path())?;
        }
    }
    Ok(())
}

// Runs one blocking file-system step off the runtime's workers.
async fn run_blocking(
    step: impl FnOnce() -> io::Result<()> + Send + 'static,
) -> Result<(), DriverError> {
    tokio::task::spawn_blocking(step)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .map_err(|error| DriverError::Internal(Box::new(error)))
}
