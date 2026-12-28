//! A helper can start long after Codex loads its lead's configuration. Each declaration
//! has a content-based path so an older thread always sees the settings that went with
//! its hooks, even while staging a replacement. Remove these files with the session.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::{
    LeftoverSweep, PathRules, create_file_atomically, create_private_folder,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::SubagentDefinition;
use sidekicks_provider::port::agent_hook::AgentCommandScope;
use sidekicks_std::file::atomic_write::write_file_atomically;

use crate::lifecycle::CODEX_HELPER_ROLES_FOLDER_NAME;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::routing::CodexMultiAgentVersion;
use crate::thread::settings::{ADDITIONAL_TOOL_SWITCHES, SHELL_TOOL_FEATURE_KEY};
use crate::tools::{CODEX_COMMAND_TOOL, CodexToolAccess};

pub(crate) mod search;

/// V1 applies this role for an unnamed non-fork, but omits it from thread metadata.
pub(crate) const DEFAULT_ROLE: &str = "default";

/// The V1 decoder defaults a missing fork flag to false and trims `agent_type`.
/// A malformed value never proves an implicit role.
pub(crate) fn implicit_v1_default(
    input: &crate::hooks::server::CodexHookInput,
    args: &serde_json::Value,
) -> bool {
    input.tool_name.as_deref() == Some(crate::hooks::collaboration::CODEX_SPAWN_TOOL)
        && matches!(
            args.get("fork_context"),
            None | Some(serde_json::Value::Bool(false))
        )
        && (args["agent_type"].is_null()
            || args["agent_type"]
                .as_str()
                .is_some_and(|role| role.trim().is_empty()))
}

/// A missing native role alone never distinguishes a full fork from an unnamed
/// V1 default. Only the same helper's recorded start can fill that omission.
pub(crate) fn effective_role<'a>(
    version: CodexMultiAgentVersion,
    reported: Option<&'a str>,
    recorded: Option<&'a str>,
) -> Option<&'a str> {
    reported.or_else(|| {
        (version == CodexMultiAgentVersion::V1 && recorded == Some(DEFAULT_ROLE))
            .then_some(DEFAULT_ROLE)
    })
}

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

/// Writes each role file privately under `roles_folder`. Codex checks blank prompts and
/// descriptions itself. Fails on a file-system error or an unavailable guest path.
pub(crate) async fn write_codex_helper_roles(
    roles_folder: &Path,
    guest: Option<(&sidekicks_provider::wsl::GuestHome, &Path)>,
    session_id: SessionId,
    definitions: &[SubagentDefinition],
) -> Result<Vec<CodexHelperRole>, DriverError> {
    if definitions.is_empty() {
        return Ok(Vec::new());
    }
    let session_folder = roles_folder.join(session_id.to_string());
    let folder = session_folder.clone();
    run_blocking(move || create_private_folder(&folder)).await?;
    let provider_folder = match guest {
        Some((guest, data)) => guest
            .mounted_path(data, &session_folder)
            .map_err(|error| DriverError::Internal(Box::new(error)))?,
        None => session_folder.clone(),
    };
    let mut roles = Vec::with_capacity(definitions.len());
    for definition in definitions {
        let text = compose_codex_role_file(definition);
        let name = format!("{}.toml", blake3::hash(text.as_bytes()));
        write_file_atomically(&session_folder.join(&name), text, ROLE_FILE_MODE)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        roles.push(CodexHelperRole {
            name: definition.name.clone(),
            description: definition.description.clone(),
            config_file: provider_path(&provider_folder, &name, guest.is_some()),
        });
    }
    Ok(roles)
}

fn provider_path(folder: &Path, name: &str, guest: bool) -> PathBuf {
    let path = folder.join(name);
    if guest {
        PathRules::NATIVE.posix_form(&path).into()
    } else {
        path
    }
}

/// Store each approved definition once. A failed fork or changed role must not redirect a
/// running command. Fails on a file collision, an inaccessible folder or a missing guest path.
pub(crate) async fn save_commands(
    service: &CodexService,
    session_id: SessionId,
    scope: AgentCommandScope,
    bytes: Vec<u8>,
) -> Result<PathBuf, DriverError> {
    if bytes.len() > AgentCommandScope::MAX_FILE_BYTES {
        return Err(DomainError::new(
            "The hook file is too large. Shorten the saved commands or remove unused hooks.",
            RefusalCode::SessionChangeRefused,
        )
        .into());
    }
    let name = scope.file_name(&bytes);
    let dependencies = service.dependencies();
    let data = &dependencies.data_folder;
    let session = data
        .join(CODEX_HELPER_ROLES_FOLDER_NAME)
        .join(session_id.to_string());
    let folder = session.join(COMMANDS_FOLDER);
    let provider_folder = match &dependencies.guest {
        Some(guest) => guest
            .mounted_path(data, &folder)
            .map_err(|error| DriverError::Internal(Box::new(error)))?,
        None => folder.clone(),
    };
    let path = folder.join(&name);
    run_blocking(move || {
        create_private_folder(&session)?;
        create_private_folder(&folder)?;
        match create_file_atomically(&path, &bytes, ROLE_FILE_MODE, LeftoverSweep::Unswept) {
            Ok(()) => Ok(()),
            Err(error)
                if error.failure.kind() == io::ErrorKind::AlreadyExists
                    && error.removal_failure.is_none()
                    && scope.read(&path)?.as_deref() == Some(bytes.as_slice()) =>
            {
                Ok(())
            }
            Err(error) => Err(io::Error::other(error)),
        }
    })
    .await?;
    Ok(provider_path(
        &provider_folder,
        &name,
        dependencies.guest.is_some(),
    ))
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
    if let Some(access) = CodexToolAccess::for_helper(definition) {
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

// Runs one blocking file-system step off the runtime's workers.
async fn run_blocking(
    step: impl FnOnce() -> io::Result<()> + Send + 'static,
) -> Result<(), DriverError> {
    tokio::task::spawn_blocking(step)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .map_err(|error| DriverError::Internal(Box::new(error)))
}
