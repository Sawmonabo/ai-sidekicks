//! Strict reads and guarded edits run beside Claude Code. Only the declarations
//! requested for a launch or edit cross back. Switch receipts contain no credentials.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_platforms::wsl::process_path;
use sidekicks_platforms::{DirectoryIdentity, distribution_of};
use sidekicks_provider::driver::mcp_server::read::binding_distribution;
use sidekicks_provider::driver::mcp_server::write::{
    McpConfigSelection, McpServerEntry, McpServerObserved, McpServerObservedEntry,
    McpServerWriteOutcome, McpServerWriteRefusal, McpWriteFailureWords,
};
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::file::real_location::resolve_real_path;
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};

use super::edit::{
    ClaudeEditTarget, ClaudeSwitchChange, edit_claude_mcp_entry, edit_claude_project_switch_offs,
};
use super::launch_probe::ProbeInput;
use super::project_key::resolve_claude_config_project_key;
use super::session_tool_servers::{LaunchDeclarations, read_names};
use super::{
    ClaudePersonConfigFiles, ConfigFile, DISABLED_MCP_SERVERS_MEMBER, MCP_SERVERS_MEMBER,
    PROJECTS_MEMBER, SERVERS_FILE, decode_config, read_checked_config, read_checked_file,
};
use crate::session::distribution::Request;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::spawn::one_shot_command::CLAUDE_MCP_WRITE_TIMEOUT;

/// One selection expected by the host. The guest reselects the files using its own login.
#[derive(Serialize, Deserialize)]
pub(crate) struct ConfigRequest {
    profile: PathBuf,
    settings: PathBuf,
    action: Action,
}

#[derive(Serialize, Deserialize)]
enum Action {
    Server {
        binding: McpServerBindingRef,
        operation: Operation,
    },
    Switches {
        working: PathBuf,
        expected: Option<String>,
        request: SwitchRequest,
    },
}

#[derive(Serialize, Deserialize)]
enum SwitchRequest {
    Read,
    Set(String, bool),
    Launch { project_files: bool },
    Probe(ProbeInput),
}

#[derive(Serialize, Deserialize)]
enum Operation {
    Read,
    Check {
        selected: String,
        expected: Option<[u8; 32]>,
    },
    Edit {
        selected: String,
        expected: Option<[u8; 32]>,
        changes: Vec<(String, Option<Value>)>,
        remaining: Duration,
    },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Observed(Option<Map<String, Value>>, String),
    Confirmed(String),
    Switches(ProjectSwitches),
    Prepared(Vec<String>),
    Changed,
    EntryChanged,
    Busy,
    Invalid,
    Unknown,
}

/// A project's key, selection and disabled names, all read on the same disk.
#[derive(Serialize, Deserialize)]
pub(crate) struct ProjectSwitches {
    /// Claude Code's project key after resolving worktrees.
    pub(crate) key: String,
    /// The project's disabled names.
    pub(crate) disabled: Vec<String>,
    /// Only needed when a launch can load personal declarations.
    pub(super) declarations: Option<Box<LaunchDeclarations>>,
    selected: String,
}

/// The original working folder and personal switch selection for an account copy.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct SwitchSource {
    working: PathBuf,
    selected: String,
    disabled: Vec<String>,
}

impl ProjectSwitches {
    /// Identifies this project's switch storage even when the declaration lives elsewhere.
    pub(crate) fn selection(&self) -> McpConfigSelection {
        McpConfigSelection::Profile(self.selected.clone())
    }

    /// Keep only the inputs needed to confirm the source of an account mirror.
    pub(super) fn into_source(self, working: &Path) -> SwitchSource {
        SwitchSource {
            working: working.to_owned(),
            selected: self.selected,
            disabled: self.disabled,
        }
    }
}

impl SwitchSource {
    fn read(&self) -> Action {
        Action::Switches {
            working: self.working.clone(),
            expected: Some(self.selected.clone()),
            request: SwitchRequest::Read,
        }
    }

    fn confirmed(&self, reply: Reply) -> io::Result<String> {
        if let Reply::Switches(current) = reply
            && current.disabled == self.disabled
        {
            Ok(current.key)
        } else {
            Err(io::ErrorKind::InvalidData.into())
        }
    }

    /// Re-resolve the source on the disk where the copy will be written, and guard
    /// the destination against a worktree change while waiting for its own lock.
    pub(super) async fn bind_mirror(
        &self,
        data: &Path,
        person: &ClaudePersonConfigFiles,
        target: &mut ConfigFile,
    ) -> io::Result<()> {
        let key = self.confirmed(self.read().apply(data, person).await?)?;
        target.bind_project(&self.working, key);
        Ok(())
    }

    /// A failed mirror may use launch exclusions only if their source is still current.
    pub(super) async fn verify_fallback(&self, access: &ConfigAccess<'_>) -> io::Result<()> {
        self.confirmed(access.run(self.read()).await?).map(drop)
    }
}

/// A selected personal profile and the disk where its changes run.
pub(crate) struct ConfigAccess<'a> {
    /// The driver's active sources.
    pub(crate) sources: &'a ClaudeSpawnSources,
    /// The process's own guest login, if any.
    pub(crate) guest: Option<&'a GuestHome>,
    /// The profile selected for this process.
    pub(crate) person: &'a ClaudePersonConfigFiles,
}

/// The exact entry expected when dispatching a scoped MCP command.
pub(crate) struct CommandTarget<'a> {
    /// The disk and profile of the command.
    pub(super) access: &'a ConfigAccess<'a>,
    /// Includes the original scope, project and name.
    pub(super) binding: &'a McpServerBindingRef,
    /// The profile fingerprint held by the pending mutation.
    pub(super) selected: &'a str,
    /// Absent for an add, the new entry for a read-back, or the original entry for removal.
    pub(super) expected: Option<&'a McpServerEntry>,
}

impl CommandTarget<'_> {
    /// Confirm the same selection and entry before guest dispatch and again before
    /// sending the declaration. Refuse a changed, redirected or unreadable entry.
    pub(crate) async fn verify(&self) -> io::Result<()> {
        let confirmed = self
            .access
            .confirmed(self.binding, self.selected.to_owned(), self.expected)
            .await;
        Self::require_current(confirmed)
    }

    fn require_current(confirmed: bool) -> io::Result<()> {
        if confirmed {
            Ok(())
        } else {
            Err(io::Error::other(
                "The selected Claude Code configuration changed.",
            ))
        }
    }

    /// Hold the selected directory across the queue. The spawner starts the bounded
    /// entry read after dequeueing, then checks the executable, path and cancellation
    /// immediately before spawn.
    pub(crate) async fn native_check(
        &self,
        executable: &ResolvedProviderExecutable,
    ) -> io::Result<(
        DropGuard,
        BoxFuture<'static, io::Result<()>>,
        impl FnOnce() -> io::Result<()> + Send + use<>,
    )> {
        let launch = executable
            .selection
            .clone()
            .ok_or(io::ErrorKind::InvalidInput)?;
        let program = executable.start.program.clone();
        let spawner = self.access.sources.spawner.clone();
        let target = select(
            &self.access.sources.data_folder,
            self.access.person,
            self.binding,
        )
        .await?;
        if selection(target.file()).await? != self.selected {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // Reuse the held selection. Selecting again would wait on our own publication lock.
        let file = target.file().clone();
        let name = self.binding.server_name().clone();
        let expected = digest(self.expected.map(McpServerEntry::members));
        let verify = Box::pin(async move {
            let key = file.project_key().map(str::to_owned);
            let current = read_checked_file(&file, move |bytes| {
                let config = decode_config(bytes)?;
                let entry = declared(Some(&config), key.as_deref(), name.as_str())?;
                Ok(digest(entry))
            })
            .await?;
            Self::require_current(current == expected)
        });
        let cancel = CancellationToken::new();
        Ok((cancel.clone().drop_guard(), verify, move || {
            launch.verify_native(&spawner, &crate::DESCRIPTOR, &program)?;
            target.file().verify_now()?;
            if cancel.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Ok(())
        }))
    }
}

impl ConfigAccess<'_> {
    async fn run(&self, action: Action) -> io::Result<Reply> {
        let Some(guest) = self.guest else {
            if matches!(action, Action::Switches { .. }) {
                let current =
                    ClaudePersonConfigFiles::for_process(self.sources, None, None).await?;
                if self.person.person_config.as_os_str() != current.person_config.as_os_str()
                    || self.person.user_settings.as_os_str() != current.user_settings.as_os_str()
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
            return action.apply(&self.sources.data_folder, self.person).await;
        };
        let request = ConfigRequest {
            profile: process_path(&self.person.person_config).into(),
            settings: process_path(&self.person.user_settings).into(),
            action,
        };
        Request::Mcp(request)
            .send(&self.sources.spawner, guest)
            .await
            .map_err(io::Error::other)
    }

    async fn server(
        &self,
        binding: &McpServerBindingRef,
        operation: Operation,
    ) -> io::Result<Reply> {
        if binding_distribution(binding) != self.guest.map(|guest| &guest.place) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.run(Action::Server {
            binding: binding.clone(),
            operation,
        })
        .await
    }

    /// Read a writable binding strictly for a mutation or recovery.
    pub(super) async fn observe(
        &self,
        binding: &McpServerBindingRef,
    ) -> io::Result<McpServerObserved> {
        let Reply::Observed(members, selected) = self.server(binding, Operation::Read).await?
        else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        Ok(McpServerObserved {
            entry: members.map_or(McpServerObservedEntry::Absent, |members| {
                McpServerObservedEntry::Present(McpServerEntry::from_members(members))
            }),
            unconfirmed_reload: None,
            selection: Some(McpConfigSelection::Profile(selected)),
            config_version: None,
            config_files: Vec::new(),
        })
    }

    /// Edit existing entries only. Before a native add or removal, verify the original state.
    pub(super) async fn prepare(
        &self,
        binding: &McpServerBindingRef,
        before: &McpServerObserved,
        desired: Option<&McpServerEntry>,
        deadline: Instant,
    ) -> Result<String, McpServerWriteOutcome> {
        let previous = match &before.entry {
            McpServerObservedEntry::Absent => None,
            McpServerObservedEntry::Present(entry) => Some(entry.members()),
            McpServerObservedEntry::Switch(_) => {
                return Err(McpServerWriteOutcome::Refused(
                    McpServerWriteRefusal::EntryChanged,
                ));
            }
        };
        let Some(McpConfigSelection::Profile(selected)) = before.selection.clone() else {
            return Err(McpServerWriteOutcome::Refused(
                McpServerWriteRefusal::ConfigFileChanged,
            ));
        };
        let expected = digest(previous);
        let operation = if let (Some(desired), Some(previous)) = (desired, previous) {
            let mut changes = Vec::new();
            for (key, value) in desired.members() {
                if previous.get(key) != Some(value) {
                    changes.push((key.clone(), Some(value.clone())));
                }
            }
            for key in previous.keys() {
                if !desired.members().contains_key(key) {
                    changes.push((key.clone(), None));
                }
            }
            Operation::Edit {
                selected,
                expected,
                changes,
                remaining: deadline.saturating_duration_since(Instant::now()),
            }
        } else {
            Operation::Check { selected, expected }
        };
        let reply = tokio::time::timeout_at(deadline, self.server(binding, operation)).await;
        let refused = match reply {
            Ok(Ok(Reply::Confirmed(selected))) => return Ok(selected),
            Ok(Ok(Reply::Busy)) => McpServerWriteRefusal::ConfigFileBusy,
            Ok(Ok(Reply::Changed)) => McpServerWriteRefusal::ConfigFileChanged,
            Ok(Ok(Reply::EntryChanged)) => McpServerWriteRefusal::EntryChanged,
            Ok(Ok(Reply::Invalid)) => McpServerWriteRefusal::ConfigFileInvalid {
                words: McpWriteFailureWords::service("The Claude Code configuration is invalid."),
            },
            Ok(Ok(
                Reply::Unknown | Reply::Observed(..) | Reply::Switches(_) | Reply::Prepared(_),
            )) => {
                return Err(McpServerWriteOutcome::Unknown {
                    reload_failure: None,
                });
            }
            Ok(Err(error)) => {
                tracing::warn!(kind = ?error.kind(), "Claude Code configuration write could not be confirmed");
                return Err(McpServerWriteOutcome::Unknown {
                    reload_failure: None,
                });
            }
            Err(error) => {
                tracing::warn!(%error, "Claude Code configuration write timed out");
                return Err(McpServerWriteOutcome::Unknown {
                    reload_failure: None,
                });
            }
        };
        Err(McpServerWriteOutcome::Refused(refused))
    }

    /// A provider command can report another scope. Confirm this exact file after it exits.
    pub(super) async fn confirmed(
        &self,
        binding: &McpServerBindingRef,
        selected: String,
        desired: Option<&McpServerEntry>,
    ) -> bool {
        matches!(
            self.server(
                binding,
                Operation::Check {
                    selected,
                    expected: digest(desired.map(McpServerEntry::members)),
                }
            )
            .await,
            Ok(Reply::Confirmed(_))
        )
    }

    /// Read the selected list, optionally applying a single managed switch before the read.
    pub(crate) async fn switches(
        &self,
        working: &Path,
        expected: Option<&ProjectSwitches>,
        change: Option<(&str, bool)>,
    ) -> io::Result<ProjectSwitches> {
        let request = change.map_or(SwitchRequest::Read, |(name, enabled)| {
            SwitchRequest::Set(name.to_owned(), enabled)
        });
        if distribution_of(working).map(|location| location.distro)
            != self
                .guest
                .map(|guest| guest.place.distro.as_str().to_owned())
            || working.to_str().is_none()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.read_switches(process_path(working).into(), expected, request)
            .await
    }

    /// Read declarations only for a launch that Claude Code allows to use them.
    pub(super) async fn launch_switches(
        &self,
        working: &Path,
        managed: bool,
        project_files: bool,
    ) -> io::Result<ProjectSwitches> {
        let request = if managed {
            SwitchRequest::Read
        } else {
            SwitchRequest::Launch { project_files }
        };
        self.read_switches(working.to_owned(), None, request).await
    }

    /// Only the disk owning this selection can populate the probe's private folder.
    pub(super) async fn prepare_probe(
        &self,
        working: &Path,
        original: &ProjectSwitches,
        input: ProbeInput,
    ) -> io::Result<Vec<String>> {
        let action = Action::Switches {
            working: working.to_owned(),
            expected: Some(original.selected.clone()),
            request: SwitchRequest::Probe(input),
        };
        let Reply::Prepared(names) = self.run(action).await? else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        if names
            .iter()
            .any(|name| !crate::spawn::environment::is_claude_telemetry_name(name))
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(names)
    }

    async fn read_switches(
        &self,
        working: PathBuf,
        expected: Option<&ProjectSwitches>,
        request: SwitchRequest,
    ) -> io::Result<ProjectSwitches> {
        let action = Action::Switches {
            working,
            expected: expected.map(|project| project.selected.clone()),
            request,
        };
        let Reply::Switches(switches) = self.run(action).await? else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        Ok(switches)
    }
}

impl ConfigRequest {
    /// Compare both original profile names with the selected guest's login before any read.
    pub(crate) async fn serve(
        self,
        data: &Path,
        person: &ClaudePersonConfigFiles,
    ) -> io::Result<Value> {
        if self.profile.as_os_str() != person.person_config.as_os_str()
            || self.settings.as_os_str() != person.user_settings.as_os_str()
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(serde_json::to_value(
            self.action.apply(data, person).await?,
        )?)
    }
}

impl Action {
    async fn apply(self, data: &Path, person: &ClaudePersonConfigFiles) -> io::Result<Reply> {
        match self {
            Self::Server { binding, operation } => {
                let started = Instant::now();
                let target = select(data, person, &binding).await?;
                let file = target.file();
                let version = selection(file).await?;
                let (selected, expected) = match &operation {
                    Operation::Read => (None, None),
                    Operation::Check { selected, expected }
                    | Operation::Edit {
                        selected, expected, ..
                    } => (Some(selected), *expected),
                };
                if selected.is_some_and(|selected| selected != &version) {
                    return Ok(Reply::Changed);
                }
                let config = read_checked_config(file).await?;
                let name = binding.server_name();
                let entry = declared(config.as_ref(), file.project_key(), name.as_str())?;
                if matches!(operation, Operation::Read) {
                    return Ok(Reply::Observed(entry.cloned(), version));
                }
                if expected != digest(entry) {
                    return Ok(Reply::EntryChanged);
                }
                let Operation::Edit {
                    changes, remaining, ..
                } = operation
                else {
                    return Ok(Reply::Confirmed(version));
                };
                let before = entry.map_or(McpServerObservedEntry::Absent, |members| {
                    McpServerObservedEntry::Present(McpServerEntry::from_members(members.clone()))
                });
                let mut members = entry.cloned().unwrap_or_default();
                for (name, value) in changes {
                    match value {
                        Some(value) => {
                            members.insert(name, value);
                        }
                        None => {
                            members.remove(&name);
                        }
                    }
                }
                let entry = McpServerEntry::from_members(members);
                let deadline = started + remaining.min(CLAUDE_MCP_WRITE_TIMEOUT);
                Ok(
                    match edit_claude_mcp_entry(target, name, &entry, &before, deadline).await {
                        McpServerWriteOutcome::Applied { .. } => Reply::Confirmed(version),
                        McpServerWriteOutcome::Refused(McpServerWriteRefusal::ConfigFileBusy) => {
                            Reply::Busy
                        }
                        McpServerWriteOutcome::Refused(McpServerWriteRefusal::EntryChanged) => {
                            Reply::EntryChanged
                        }
                        McpServerWriteOutcome::Refused(
                            McpServerWriteRefusal::ConfigFileChanged,
                        ) => Reply::Changed,
                        McpServerWriteOutcome::Refused(_) => Reply::Invalid,
                        McpServerWriteOutcome::Unknown { .. } => Reply::Unknown,
                    },
                )
            }
            Self::Switches {
                working,
                expected,
                request,
            } => {
                let file = profile_for_project(data, person, &working).await?;
                let selected = selection(&file).await?;
                if expected
                    .as_ref()
                    .is_some_and(|expected| expected != &selected)
                {
                    return Ok(Reply::Changed);
                }
                if let SwitchRequest::Set(name, enabled) = &request {
                    if expected.is_none() {
                        return Ok(Reply::Changed);
                    }
                    let change = ClaudeSwitchChange::Set {
                        server_name: name,
                        enabled: *enabled,
                    };
                    if !matches!(
                        edit_claude_project_switch_offs(&file, change).await,
                        McpServerWriteOutcome::Applied { .. }
                    ) {
                        return Ok(Reply::Unknown);
                    }
                }
                let config = read_checked_config(&file).await?;
                let key = file.project_key().ok_or(io::ErrorKind::InvalidData)?;
                let disabled = read_names(config.as_ref(), key, DISABLED_MCP_SERVERS_MEMBER)?;
                if let SwitchRequest::Probe(input) = request {
                    if expected.is_none() {
                        return Ok(Reply::Changed);
                    }
                    let declarations =
                        LaunchDeclarations::read(config, key, Some(&working)).await?;
                    let telemetry = input
                        .prepare(data, person, &file, declarations, &disabled)
                        .await?;
                    file.verify().await?;
                    return Ok(Reply::Prepared(telemetry));
                }
                let declarations = if let SwitchRequest::Launch { project_files } = request {
                    let declarations = LaunchDeclarations::read(
                        config,
                        key,
                        project_files.then_some(working.as_path()),
                    )
                    .await?;
                    if project_files {
                        file.verify().await?;
                    }
                    Some(Box::new(declarations))
                } else {
                    None
                };
                Ok(Reply::Switches(ProjectSwitches {
                    key: key.to_owned(),
                    disabled,
                    declarations,
                    selected,
                }))
            }
        }
    }
}

/// Compare the complete declaration independent of member order. Keep the result private.
pub(crate) fn digest(members: Option<&Map<String, Value>>) -> Option<[u8; 32]> {
    members.map(|members| {
        let mut value = Value::Object(members.clone());
        value.sort_all_objects();
        let mut hash = blake3::Hasher::new();
        serde_json::to_writer(&mut hash, &value).expect("a JSON value serializes");
        *hash.finalize().as_bytes()
    })
}

// Missing ancestors are allowed. A non-object anywhere in the selected chain is malformed.
fn declared<'a>(
    config: Option<&'a Value>,
    key: Option<&str>,
    name: &str,
) -> io::Result<Option<&'a Map<String, Value>>> {
    let mut entry = config;
    let project = key.map(|key| [PROJECTS_MEMBER, key]);
    for part in project
        .into_iter()
        .flatten()
        .chain([MCP_SERVERS_MEMBER, name])
    {
        let Some(value) = entry else {
            return Ok(None);
        };
        entry = value
            .as_object()
            .ok_or(io::ErrorKind::InvalidData)?
            .get(part);
    }
    entry
        .map(|value| {
            value
                .as_object()
                .ok_or_else(|| io::ErrorKind::InvalidData.into())
        })
        .transpose()
}

async fn profile_for_project(
    data: &Path,
    person: &ClaudePersonConfigFiles,
    root: &Path,
) -> io::Result<ConfigFile> {
    if !root.is_absolute() || distribution_of(root).is_some() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let key = resolve_claude_config_project_key(root.to_str().ok_or(io::ErrorKind::InvalidData)?)
        .await
        .map_err(io::Error::other)?;
    let mut file = person.edit_file(data).await?;
    file.bind_project(root, key);
    Ok(file)
}

async fn select(
    data: &Path,
    person: &ClaudePersonConfigFiles,
    binding: &McpServerBindingRef,
) -> io::Result<ClaudeEditTarget> {
    match binding {
        McpServerBindingRef::User { .. } => Ok(ClaudeEditTarget::PersonConfig {
            path: person.edit_file(data).await?,
        }),
        McpServerBindingRef::Local { scope_ref, .. } => Ok(ClaudeEditTarget::PersonConfig {
            path: profile_for_project(data, person, Path::new(scope_ref.as_str())).await?,
        }),
        McpServerBindingRef::Project { scope_ref, .. } => {
            let root = Path::new(scope_ref.as_str());
            if !root.is_absolute() || distribution_of(root).is_some() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let resolved = resolve_real_path(root).await?;
            if distribution_of(&resolved).is_some() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let mut path = ConfigFile::personal(&root.join(SERVERS_FILE), data, None).await?;
            if path.file != resolved.join(SERVERS_FILE) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            path.exclude_personal(person).await?;
            Ok(ClaudeEditTarget::ProjectServersFile { path })
        }
        McpServerBindingRef::Managed { .. }
        | McpServerBindingRef::Plugin { .. }
        | McpServerBindingRef::Connector { .. } => Err(io::ErrorKind::InvalidInput.into()),
    }
}

// Preserve concurrent edits to other members. Bind the mutation to the exact
// configuration name, its resolved parent and the original project key.
async fn selection(file: &ConfigFile) -> io::Result<String> {
    let file = file.clone();
    let path = file.file.clone();
    read_within_ceiling(&path, move |path| {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let identity = DirectoryIdentity::read(parent)?;
        if identity.is_ambiguous() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        file.parent.require_identity(parent, identity)?;
        let mut hash = blake3::Hasher::new();
        serde_json::to_writer(&mut hash, &(identity, &file.path, path, file.project_key()))?;
        Ok(hash.finalize().to_hex().to_string())
    })
    .await
}
