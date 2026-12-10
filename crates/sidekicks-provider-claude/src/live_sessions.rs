//! Claude Code's live-session registry: the `sessions/<pid>.json` file each running Claude Code
//! session keeps in its config folder, naming the session and how to reach it. The registry is
//! Claude Code's, written while the daemon reads it and shaped by its version, so it is read at
//! each call, never cached or watched, every field is optional, and a file that cannot be read
//! still says a session is running there.

use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;
use sidekicks_platforms::PathRules;
use sidekicks_provider::account::errors::ProviderAccountRegistryError;
use sidekicks_provider::account::registry::ProviderAccountRegistry;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    StandaloneTerminalActivity, StandaloneTerminalSession,
};
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::lenient_json::read_lenient;
use sidekicks_std::file::real_location::resolve_real_location;

use crate::DESCRIPTOR;
use crate::inbox::address::is_inbox_socket_name;
use crate::lifecycle::ClaudeDriver;
use crate::spawn::environment::claude_config_folder;
use crate::spawn::launch::ClaudeProcessLauncher;

/// The registry's folder inside a Claude Code config folder.
const REGISTRY_FOLDER: &str = "sessions";

/// The extension of a session's registry file, `<pid>.json`.
const REGISTRY_FILE_EXTENSION: &str = "json";

/// A host app's session id in the one form Claude Code takes, `local_` then 8 to 72 lowercase hex
/// digits or dashes; Claude Code reads a recipient in this form as a session rather than a name.
pub(crate) static HOST_SESSION_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^local_[0-9a-f-]{8,72}$").expect("the pattern is valid"));

/// One running Claude Code session as its registry file names it; each field is `None` where the
/// file left it out, gave it another type, or could not be read at all.
#[derive(Debug)]
pub(crate) struct ClaudeLiveSession {
    /// The session's id, `sessionId`.
    pub(crate) session_id: Option<String>,
    /// The name other sessions address it by.
    pub(crate) name: Option<String>,
    /// Whether the session is working or idle, in Claude Code's words.
    pub(crate) status: Option<String>,
    /// The session's inbox socket, `messagingSocketPath`.
    pub(crate) socket: Option<PathBuf>,
    /// The folder the session runs in, `cwd`.
    pub(crate) working_folder: Option<PathBuf>,
    /// The id a host app gave the session, `hostSessionId`, kept only in [`HOST_SESSION_ID`]'s
    /// form, as Claude Code keeps it.
    pub(crate) host_session_id: Option<String>,
    /// The registry file the entry was read from.
    pub(crate) registry_file: PathBuf,
    /// The session's process id, from the file's name.
    pub(crate) process_id: u32,
}

/// The fields of a registry file the daemon reads; every other field is skipped unread.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegistryFile {
    #[serde(default, deserialize_with = "read_lenient")]
    session_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    name: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    status: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    messaging_socket_path: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    cwd: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    host_session_id: Option<String>,
}

/// Every folder Claude Code's live-session registry is kept in, as
/// [`read_claude_registry_folders`] reads them for `driver`. Fails while the account registry is
/// unregistered and as the read fails.
pub(crate) async fn read_registry_folders(
    driver: &ClaudeDriver,
) -> Result<Vec<PathBuf>, DriverError> {
    let accounts = driver
        .sources
        .ports
        .provider_account_registry
        .require_port()
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    read_claude_registry_folders(&driver.sources.base_environment, accounts)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))
}

/// The config folders whose registries name the Claude Code sessions on this machine: the
/// person's own, from `base_environment`, then each Claude account's home, a folder already listed
/// skipped. Fails when the accounts cannot be read.
pub(crate) async fn read_claude_registry_folders(
    base_environment: &[(String, String)],
    accounts: &ProviderAccountRegistry,
) -> Result<Vec<PathBuf>, ProviderAccountRegistryError> {
    let mut folders: Vec<PathBuf> = claude_config_folder(base_environment, PathRules::NATIVE)
        .into_iter()
        .collect();
    for account in accounts.list(Some(DESCRIPTOR.provider_id())).await? {
        let folder = account.credential_home.path().to_path_buf();
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    Ok(folders)
}

/// Every session the registries under `config_folders` name, each folder in the order given and
/// its files by process id. A folder with no registry answers nothing, and a file that is not
/// JSON, or went between the listing and the read, answers only its file and process id; nothing
/// here fails.
pub(crate) async fn read_live_sessions(config_folders: &[PathBuf]) -> Vec<ClaudeLiveSession> {
    let mut sessions = Vec::new();
    for config_folder in config_folders {
        let registry = config_folder.join(REGISTRY_FOLDER);
        let mut files = match list_registry_files(&registry).await {
            Ok(files) => files,
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    tracing::debug!(
                        registry = %registry.display(),
                        error = &error as &(dyn Error + 'static),
                        "the live-session registry could not be listed",
                    );
                }
                continue;
            }
        };
        files.sort_unstable_by_key(|(process_id, _)| *process_id);
        for (process_id, registry_file) in files {
            sessions.push(read_registry_file(process_id, registry_file).await);
        }
    }
    sessions
}

/// The sessions the registries under `config_folders` name that a person runs on their own, in
/// [`read_live_sessions`]' order. Every process `launcher` started and is still running is left
/// out, a session's own and each short process beside it, as is one listening on a socket the
/// daemon named, so a session's process an earlier start of the daemon left stays out too, and
/// one whose file names no id, which nothing could address.
pub(crate) async fn read_standalone_sessions(
    config_folders: &[PathBuf],
    launcher: &ClaudeProcessLauncher,
) -> Vec<StandaloneTerminalSession> {
    let sessions = read_live_sessions(config_folders).await;
    // Read after the files, so a process started before its file was written is among them.
    let started = launcher.live_process_ids();
    sessions
        .into_iter()
        .filter(|session| !started.contains(&session.process_id) && !is_hosted(session))
        .filter_map(|session| {
            Some(StandaloneTerminalSession {
                id: session.session_id?,
                name: session.name,
                folder: session.working_folder,
                activity: read_activity(session.status.as_deref()),
            })
        })
        .collect()
}

// What a session whose registry file reads `status` is doing: Claude Code writes `busy` while a
// turn runs and `waiting` while it waits on the person; anything else reads idle.
fn read_activity(status: Option<&str>) -> StandaloneTerminalActivity {
    match status {
        Some("busy") => StandaloneTerminalActivity::Working,
        Some("waiting") => StandaloneTerminalActivity::WaitingOnPerson,
        _ => StandaloneTerminalActivity::Idle,
    }
}

// Whether `session` listens on a socket the daemon named, which only a process it started does.
fn is_hosted(session: &ClaudeLiveSession) -> bool {
    session
        .socket
        .as_deref()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .is_some_and(is_inbox_socket_name)
}

/// The sessions in `sessions` named `name`, in their order there; a name several sessions share
/// answers each.
pub(crate) fn by_name<'a>(
    sessions: &'a [ClaudeLiveSession],
    name: &str,
) -> impl Iterator<Item = &'a ClaudeLiveSession> {
    sessions
        .iter()
        .filter(move |session| session.name.as_deref() == Some(name))
}

/// The session in `sessions` whose inbox is the socket `address` names, a leading `uds:` dropped.
/// Both sides are compared with every link in their folders resolved, so `/tmp` meets
/// `/private/tmp`; each folder is resolved once per call, and a session whose folder cannot be
/// resolved is passed over, logged. Fails as the address's own folder cannot be resolved.
pub(crate) async fn by_socket<'a>(
    sessions: &'a [ClaudeLiveSession],
    address: &str,
) -> io::Result<Option<&'a ClaudeLiveSession>> {
    let mut resolved_folders = HashMap::new();
    let socket = Path::new(address.strip_prefix("uds:").unwrap_or(address));
    let Some(wanted) = resolve_socket(socket, &mut resolved_folders).await? else {
        return Ok(None);
    };
    for session in sessions {
        let Some(socket) = session.socket.as_deref() else {
            continue;
        };
        match resolve_socket(socket, &mut resolved_folders).await {
            Ok(resolved) if resolved.as_ref() == Some(&wanted) => return Ok(Some(session)),
            Ok(_) => {}
            Err(error) => tracing::debug!(
                registry_file = %session.registry_file.display(),
                error = &error as &(dyn Error + 'static),
                "a running session's socket folder could not be resolved, so it was passed over",
            ),
        }
    }
    Ok(None)
}

/// Whether `address`, a leading `uds:` dropped, names the socket at `socket`: the same text, or the
/// same file once the links in both folders are resolved. A folder that cannot be resolved holds
/// no socket the other names.
pub(crate) async fn names_socket(address: &str, socket: &str) -> bool {
    let address = address.strip_prefix("uds:").unwrap_or(address);
    if address == socket {
        return true;
    }
    let mut resolved_folders = HashMap::new();
    let wanted = resolve_socket(Path::new(address), &mut resolved_folders).await;
    let held = resolve_socket(Path::new(socket), &mut resolved_folders).await;
    matches!((wanted, held), (Ok(Some(wanted)), Ok(Some(held))) if wanted == held)
}

// `socket` with its folder's links resolved, each folder once through `resolved_folders`; `None`
// for a path with no folder or no file name.
async fn resolve_socket(
    socket: &Path,
    resolved_folders: &mut HashMap<PathBuf, PathBuf>,
) -> io::Result<Option<PathBuf>> {
    let (Some(folder), Some(name)) = (socket.parent(), socket.file_name()) else {
        return Ok(None);
    };
    let resolved = if let Some(resolved) = resolved_folders.get(folder) {
        resolved.clone()
    } else {
        let resolved = resolve_real_location(folder).await?;
        resolved_folders.insert(folder.to_path_buf(), resolved.clone());
        resolved
    };
    Ok(Some(resolved.join(name)))
}

// Each `<pid>.json` file in `registry` with its process id; the key files beside them are never
// opened.
async fn list_registry_files(registry: &Path) -> io::Result<Vec<(u32, PathBuf)>> {
    let mut entries = tokio::fs::read_dir(registry).await?;
    let mut files = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str())
            != Some(REGISTRY_FILE_EXTENSION)
        {
            continue;
        }
        let process_id = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.parse::<u32>().ok());
        if let Some(process_id) = process_id {
            files.push((process_id, path));
        }
    }
    Ok(files)
}

// One registry file's session: the fields it names, or none where it cannot be read as JSON.
async fn read_registry_file(process_id: u32, registry_file: PathBuf) -> ClaudeLiveSession {
    let fields = tokio::fs::read(&registry_file)
        .await
        .ok()
        .and_then(|bytes| serde_json::from_str::<RegistryFile>(&decode_inbound_json(&bytes)).ok());
    let Some(fields) = fields else {
        return ClaudeLiveSession {
            session_id: None,
            name: None,
            status: None,
            socket: None,
            working_folder: None,
            host_session_id: None,
            registry_file,
            process_id,
        };
    };
    ClaudeLiveSession {
        session_id: fields.session_id,
        name: fields.name,
        status: fields.status,
        socket: fields.messaging_socket_path.map(PathBuf::from),
        working_folder: fields.cwd.map(PathBuf::from),
        host_session_id: fields
            .host_session_id
            .filter(|id| HOST_SESSION_ID.is_match(id)),
        registry_file,
        process_id,
    }
}
