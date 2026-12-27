//! Claude Code's live-session registry: the `sessions/<pid>.json` file each running Claude Code
//! session keeps in its config folder, read to verify a writer or find an inbox socket, which no
//! supported answer gives: delivery to a session typed in a terminal finds its socket by its
//! `sessionId`, and the send hook judges a target by the `name`, socket and `hostSessionId` each
//! running session's entry holds. The list of those sessions is Claude Code's own
//! `claude agents --json`. Claude can rewrite the registry during a read. Each
//! lookup reads it afresh. Watches only invalidate an earlier reading. Fields are
//! optional, and an unreadable file can still belong to a running session.

use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::SystemTime;

use futures::stream::{FuturesUnordered, StreamExt as _};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::session::ownership::ConversationWriter;
use sidekicks_platforms::{
    LocalSocketAddress, PathRules, PinnedProcess, ProcessRecord, local_socket_address,
    pin_live_process, pin_process_for_inspection,
};
use sidekicks_provider::account::errors::ProviderAccountRegistryError;
use sidekicks_provider::account::registry::ProviderAccountRegistry;
use sidekicks_provider::account::resolver::credential_home_folders;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_messages::{WriterRead, conversation_reference};
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::installation::UpdateSource;
use sidekicks_provider::lenient_json::read_lenient;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_workspace::file_watch::{FileWatch, FileWatchNotice, WalkFilter, WatchedRoot};

use crate::DESCRIPTOR;
use crate::inbox::distribution::GuestTerminal;
use crate::lifecycle::internal;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::spawn::environment::claude_config_folder;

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
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ClaudeLiveSession {
    /// The session's id, `sessionId`.
    pub(crate) session_id: Option<String>,
    /// The name other sessions address it by.
    pub(crate) name: Option<String>,
    /// The session's inbox socket, `messagingSocketPath`.
    pub(crate) socket: Option<PathBuf>,
    /// The id a host app gave the session, `hostSessionId`, kept only in [`HOST_SESSION_ID`]'s
    /// form, as Claude Code keeps it.
    pub(crate) host_session_id: Option<String>,
    /// The registry file the entry was read from.
    pub(crate) registry_file: PathBuf,
    /// The session's process id, from the file's name.
    pub(crate) process_id: u32,
}

/// The process that owned a registry entry before preparing the exchange.
#[derive(Serialize, Deserialize)]
pub(crate) struct TerminalSession {
    /// A guest stream must be opened by the host against this same selected login.
    #[serde(skip)]
    pub(crate) guest: Option<GuestTerminal>,
    /// The provider's live session record.
    pub(crate) session: ClaudeLiveSession,
    /// Its identity, to compare with the connected peer on each write.
    pub(crate) process: ProcessRecord,
}

/// Check only entries that could represent this conversation. A stale registry
/// file without a living process cannot keep the conversation locked. Compare an
/// app process using its launch pin, since a PID by itself can be reused.
pub(crate) async fn conversation_writer(
    folder: &Path,
    native: &str,
    app: Option<PinnedProcess>,
    read: WriterRead,
) -> io::Result<ConversationWriter> {
    let mut ended: Option<ProcessRecord> = None;
    loop {
        let files = registry_files(&folder.join(REGISTRY_FOLDER)).await?;
        let mut external = None;
        for (process_id, file) in files {
            let session = read_registry_file(process_id, file.clone()).await;
            if session.session_id.as_deref().is_some_and(|id| id != native) {
                continue;
            }
            let Some((candidate, process)) = pin_writer(process_id).await? else {
                continue;
            };
            if ended
                .as_ref()
                .is_some_and(|previous| previous.same_process(&process))
            {
                continue;
            }
            if let Some(pin) = &app
                && pin
                    .record()?
                    .is_some_and(|owner| owner.same_process(&process))
            {
                continue;
            }
            // A registry update may have been in progress. Require the same entry
            // after verifying the process and refuse an undecidable match.
            let confirmed = read_registry_file(process_id, file).await;
            if confirmed
                .session_id
                .as_deref()
                .is_some_and(|id| id != native)
            {
                continue;
            }
            if confirmed.session_id.as_deref() != Some(native) || external.is_some() {
                return Ok(ConversationWriter::Unverified);
            }
            external = Some((candidate, process));
        }
        let Some((owner, record)) = external else {
            return Ok(ConversationWriter::Available);
        };
        if read != WriterRead::AfterExit {
            return Ok(ConversationWriter::External);
        }
        owner.wait_for_end().await?;
        // The child may still have an unreaped entry with the very same
        // start mark. A new process with that PID must be checked again.
        ended = Some(record);
    }
}

/// Only a unique entry in the original home can receive a message or idle request.
pub(crate) async fn terminal_session(
    folder: &Path,
    place: Option<&WslPlace>,
    reference: &str,
) -> io::Result<Option<TerminalSession>> {
    let mut matches = read_live_sessions(&[folder.to_owned()])
        .await
        .into_iter()
        .filter(|session| {
            let Some(home) = session.registry_file.parent().and_then(Path::parent) else {
                return false;
            };
            session.session_id.as_deref().is_some_and(|id| {
                conversation_reference(&DESCRIPTOR.provider_id(), place, home, id)
                    .text()
                    .as_str()
                    == reference
            })
        });
    let Some(session) = matches.next().filter(|_| matches.next().is_none()) else {
        return Ok(None);
    };
    run_on_blocking_thread(move || {
        let Some(pin) = pin_process_for_inspection(session.process_id)? else {
            return Ok(None);
        };
        Ok(pin.record()?.map(|process| TerminalSession {
            session,
            process,
            guest: None,
        }))
    })
    .await
    .map_err(io::Error::from)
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
    messaging_socket_path: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    host_session_id: Option<String>,
}

/// A config folder whose registry names the Claude Code sessions on this machine.
pub(crate) enum ClaudeRegistryHome {
    /// The person's own, as the daemon's environment names it.
    Person(PathBuf),
    /// A Claude account's home, with its credential store.
    Account(ProviderAccountFolders),
    /// An existing personal or registered profile in a running distribution.
    Distribution {
        /// The verified distribution login and original launch scope.
        guest: Arc<GuestHome>,
        /// The configuration folder in the provider's own spelling.
        folder: PathBuf,
    },
}

impl ClaudeRegistryHome {
    /// The namespace for both the registry and its process ids.
    pub(crate) fn place(&self) -> Option<&WslPlace> {
        match self {
            Self::Distribution { guest, .. } => Some(&guest.place),
            Self::Person(_) | Self::Account(_) => None,
        }
    }

    /// The config folder the registry sits in.
    pub(crate) fn config_folder(&self) -> &Path {
        match self {
            Self::Person(folder) => folder,
            Self::Account(folders) => &folders.configuration_folder,
            Self::Distribution { folder, .. } => folder,
        }
    }
}

// The personal registry comes first where it is distinct from the registered accounts.
async fn read_claude_registry_homes(
    person: Option<PathBuf>,
    accounts: &ProviderAccountRegistry,
) -> Result<Vec<ClaudeRegistryHome>, ProviderAccountRegistryError> {
    let mut homes: Vec<ClaudeRegistryHome> = Vec::new();
    for account in accounts.list(Some(DESCRIPTOR.provider_id())).await? {
        let folders = credential_home_folders(Some(&DESCRIPTOR), &account.credential_home);
        if !homes
            .iter()
            .any(|home| home.config_folder() == folders.configuration_folder.as_path())
        {
            homes.push(ClaudeRegistryHome::Account(folders));
        }
    }
    if let Some(folder) = person
        && !homes.iter().any(|home| home.config_folder() == folder)
    {
        homes.insert(0, ClaudeRegistryHome::Person(folder));
    }
    Ok(homes)
}

/// The config folders for a registry read. Fails when the accounts cannot be listed.
pub(crate) async fn read_claude_registry_folders(
    base_environment: &[(String, String)],
    accounts: &ProviderAccountRegistry,
) -> Result<Vec<PathBuf>, ProviderAccountRegistryError> {
    let person = claude_config_folder(base_environment, PathRules::NATIVE);
    Ok(config_folders(
        &read_claude_registry_homes(person, accounts).await?,
    ))
}

/// A personal command must never run on a managed folder with the login's credentials.
pub(crate) async fn personal_registry_folder(
    sources: &ClaudeSpawnSources,
    environment: &[(String, String)],
) -> Result<Option<PathBuf>, DriverError> {
    let Some(folder) = claude_config_folder(environment, PathRules::NATIVE) else {
        return Ok(None);
    };
    if !folder.is_absolute()
        || UpdateSource::is_managed_native_profile(&sources.data_folder, &folder)
            .await
            .map_err(internal)?
    {
        return Ok(None);
    }
    Ok(Some(folder))
}

/// The personal and registered homes available to the driver's session commands.
/// Fails while the account registry is unregistered and as the accounts cannot be read.
pub(crate) async fn read_driver_registry_homes(
    sources: &ClaudeSpawnSources,
) -> Result<Vec<ClaudeRegistryHome>, DriverError> {
    let accounts = sources
        .ports
        .provider_account_registry
        .require_port()
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    let person = personal_registry_folder(sources, &sources.base_environment.snapshot()).await?;
    read_claude_registry_homes(person, accounts)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))
}

/// The config folder of each of `homes`, in their order.
pub(crate) fn config_folders(homes: &[ClaudeRegistryHome]) -> Vec<PathBuf> {
    homes
        .iter()
        .map(|home| home.config_folder().to_path_buf())
        .collect()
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

// Compare pipes by name and socket files by their containing folder, resolving each folder once.
async fn resolve_socket(
    socket: &Path,
    resolved_folders: &mut HashMap<PathBuf, PathBuf>,
) -> io::Result<Option<PathBuf>> {
    let socket = match local_socket_address(socket) {
        Some(LocalSocketAddress::NamedPipe(pipe)) => return Ok(Some(pipe)),
        Some(LocalSocketAddress::File(path)) => path,
        None => return Ok(None),
    };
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

/// Only enough information to invalidate a saved conversation and request the
/// provider's current activity. Never grants permission to write.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RegistryMember {
    /// Process in the execution place that owns this registry.
    pub(crate) pid: u32,
    /// A missing id leaves its identity unknown.
    pub(crate) native: Option<String>,
    /// A registry rewrite can mean a change in activity even with the same id.
    modified: Option<SystemTime>,
    /// A reused process number is a different writer.
    process: ProcessRecord,
}

/// One filtered watch per configuration home in the place running Claude.
/// Also observe process exits, since a crash can leave the last registry file behind.
pub(crate) struct RegistryWatch {
    registry: PathBuf,
    files: FileWatch,
    live: Option<Vec<PinnedProcess>>,
}

impl RegistryWatch {
    /// Arm before taking the first snapshot. The sessions folder may not yet exist.
    pub(crate) async fn open(home: PathBuf) -> io::Result<Self> {
        let root = WatchedRoot {
            path: home.clone(),
            filter: WalkFilter::new(|path| {
                path.as_os_str().is_empty()
                    || path.strip_prefix(REGISTRY_FOLDER).is_ok_and(|entry| {
                        entry.as_os_str().is_empty()
                            || (entry.components().count() == 1 && registry_pid(entry).is_some())
                    })
            }),
        };
        let (files, _) = <FileWatch>::start(vec![root])
            .await
            .map_err(io::Error::other)?;
        Ok(Self {
            registry: home.join(REGISTRY_FOLDER),
            files,
            live: None,
        })
    }

    /// Read once at startup and again after a coalesced file change or a pinned exit.
    pub(crate) async fn next(&mut self) -> io::Result<Vec<RegistryMember>> {
        if let Some(live) = self.live.as_ref() {
            let mut exits = live
                .iter()
                .map(PinnedProcess::wait_for_end)
                .collect::<FuturesUnordered<_>>();
            tokio::select! {
                notice = self.files.next_notice() => match notice {
                    Some(FileWatchNotice::Changed(_) | FileWatchNotice::Incomplete) => {}
                    Some(FileWatchNotice::Failed(error)) => return Err(io::Error::other(error)),
                    None => return Err(io::Error::other("Claude's session watch is unavailable")),
                },
                Some(exit) = exits.next() => exit?,
            }
        }
        let files = registry_files(&self.registry).await?;
        let mut members = Vec::new();
        let mut live = Vec::new();
        for (pid, path) in files {
            let Some((owner, process)) = pin_writer(pid).await? else {
                continue;
            };
            let modified = tokio::fs::metadata(&path)
                .await
                .ok()
                .and_then(|metadata| metadata.modified().ok());
            let session = read_registry_file(pid, path).await;
            members.push(RegistryMember {
                pid,
                native: session.session_id,
                modified,
                process,
            });
            live.push(owner);
        }
        members.sort_unstable_by_key(|member| member.pid);
        self.live = Some(live);
        Ok(members)
    }
}

async fn pin_writer(pid: u32) -> io::Result<Option<(PinnedProcess, ProcessRecord)>> {
    run_on_blocking_thread(move || {
        let Some(owner) = pin_live_process(pid)? else {
            return Ok(None);
        };
        Ok(owner.record()?.map(|process| (owner, process)))
    })
    .await
    .map_err(io::Error::from)
}

async fn registry_files(registry: &Path) -> io::Result<Vec<(u32, PathBuf)>> {
    match list_registry_files(registry).await {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        result => result,
    }
}

fn registry_pid(path: &Path) -> Option<u32> {
    if path.extension()?.to_str()? != REGISTRY_FILE_EXTENSION {
        return None;
    }
    path.file_stem()?.to_str()?.parse().ok()
}

// Each `<pid>.json` file in `registry` with its process id; the key files beside them are never
// opened.
async fn list_registry_files(registry: &Path) -> io::Result<Vec<(u32, PathBuf)>> {
    let mut entries = tokio::fs::read_dir(registry).await?;
    let mut files = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if let Some(process_id) = registry_pid(&path) {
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
            socket: None,
            host_session_id: None,
            registry_file,
            process_id,
        };
    };
    ClaudeLiveSession {
        session_id: fields.session_id,
        name: fields.name,
        socket: fields.messaging_socket_path.map(PathBuf::from),
        host_session_id: fields
            .host_session_id
            .filter(|id| HOST_SESSION_ID.is_match(id)),
        registry_file,
        process_id,
    }
}
