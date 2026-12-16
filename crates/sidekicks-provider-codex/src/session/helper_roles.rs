//! The helpers a session's Codex conversation may start, as Codex's own role files: one file per
//! helper in the daemon's folder for the session, each a config layer Codex reads when the lead
//! starts that helper, and the conversation pointed at each file by name. The folder is rewritten
//! at every start and resume, and removed with the session's other daemon state.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::SubagentDefinition;
use sidekicks_std::file::atomic_write::write_file_atomically;

use crate::thread::settings::{ADDITIONAL_TOOL_SWITCHES, SHELL_TOOL_FEATURE_KEY};
use crate::tools::{CODEX_COMMAND_TOOL, CodexBuiltInAccess};

/// A role file is readable and writable by the person alone.
pub(crate) const ROLE_FILE_MODE: u32 = 0o600;

/// One helper as the conversation's config names it: its role and the file that defines it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexHelperRole {
    /// The helper's name, which the lead's helper tool takes as the role.
    pub(crate) name: String,
    /// When the lead should hand work to it.
    pub(crate) description: String,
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
/// the person, and removes any file an earlier start left there; with no definitions the folder
/// goes. Each file is replaced in one rename, so a helper starting meanwhile reads a whole file. A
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
    if files.is_empty() {
        remove_codex_helper_roles(roles_folder, session_id).await?;
        return Ok(Vec::new());
    }
    let session_folder = roles_folder.join(session_id.to_string());
    let folder = session_folder.clone();
    run_blocking(move || sidekicks_platforms::create_private_folder(&folder)).await?;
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
    let session_folder = match guest {
        Some((guest, data)) => guest
            .mounted_path(data, &session_folder)
            .map_err(|error| DriverError::Internal(Box::new(error)))?,
        None => session_folder,
    };
    Ok(definitions
        .iter()
        .zip(file_names)
        .map(|(definition, file_name)| CodexHelperRole {
            name: definition.name.clone(),
            description: definition.description.clone(),
            config_file: if guest.is_some() {
                sidekicks_platforms::PathRules::NATIVE
                    .posix_form(&session_folder.join(file_name))
                    .into()
            } else {
                session_folder.join(file_name)
            },
        })
        .collect())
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

// Removes each entry of `folder` not named in `kept`: role files an earlier start wrote and any
// temporary file a crashed write left.
fn remove_stale_entries(folder: &Path, kept: &HashSet<String>) -> io::Result<()> {
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let is_kept = entry
            .file_name()
            .to_str()
            .is_some_and(|file_name| kept.contains(file_name));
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
