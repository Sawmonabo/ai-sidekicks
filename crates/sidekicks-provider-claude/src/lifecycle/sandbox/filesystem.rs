//! A provider-launched server and a private resource copy run with the same
//! service grants and the same person's and administrator's sandbox settings.
//! Resolve paths before sending them to the server's machine. Inspect the
//! working tree only on that machine.

use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::session::controls::events::SessionAddedFolderReach;
use sidekicks_provider::driver::command_sandbox::stdio::{StdioHelper, StdioSandbox, StdioSession};
use sidekicks_provider::driver::command_sandbox::{SandboxInput, SandboxRequest};
use sidekicks_provider::git_folder::protected_set::ProtectedGitNames;
use sidekicks_std::missing_entry::is_missing_entry;
use sidekicks_workspace::git::GIT_ENTRY_NAME;

use super::{Network, managed_only};
use crate::session::added_folders::{
    ClaudeAddedFolderPlaces, ClaudeSandboxSource, claude_sandbox_sources, placed_claude_folders,
};
use crate::session::rules::{
    CLAUDE_SHARED_SETTINGS_FILE, CLAUDE_USER_SETTINGS_FILE, ClaudeRulesError, local_settings_path,
    settings_path,
};
use crate::session::settings_file::find_claude_setting;
use crate::session::transport::control::{
    ClaudeSandboxFilesystem, ClaudeSandboxSettings, ClaudeSettingsReply, POLICY_SETTINGS_SOURCE,
};
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::spawn::settings::compose_claude_sandbox_settings;

/// The service's side of a launch, without a process handle, command
/// channel or copy of the account's environment.
pub(crate) struct ClaudeServerSandbox {
    command: StdioSandbox,
    places: ClaudeAddedFolderPlaces<'static>,
    allow_write: Vec<PathBuf>,
    deny_write: Vec<String>,
}

impl ClaudeSpawnBoundLegs {
    /// Re-read the checkout for a live permission change or a new resource reader.
    pub(crate) async fn live_sandbox(
        &self,
        posture: &ExecutionPosture,
    ) -> Result<ClaudeSandboxSettings, ClaudeRulesError> {
        let git = ProtectedGitNames::read(
            &self.working_directory,
            self.git_common_folder.as_deref(),
            self.guest.as_deref(),
        )
        .await
        .map_err(ClaudeRulesError::GitPaths)?;
        Ok(compose_claude_sandbox_settings(
            posture.writable_roots(),
            self.command_channel.as_deref(),
            &self.sandbox_write_denials(),
            git.as_ref(),
        ))
    }

    /// Bind the actual grants and protections sent to this process. A prefix
    /// can be waiting for its settings while the driver is still initializing.
    pub(crate) fn server_sandbox(
        &self,
        helper: StdioHelper,
        filesystem: &ClaudeSandboxFilesystem,
    ) -> ClaudeServerSandbox {
        let rules = self.path_rules();
        let mut deny_write = filesystem.deny_write.clone();
        if let Some(home) = self.config_folder() {
            for name in [CLAUDE_USER_SETTINGS_FILE, "commands", "agents"] {
                deny_write.push(rules.join(&home.to_string_lossy(), name));
            }
        }
        ClaudeServerSandbox {
            command: StdioSandbox {
                helper,
                working_folder: self.working_directory.clone(),
                guest_command: self.guest.as_ref().and_then(|home| home.command.clone()),
                deny_paths: self.credential_deny_paths.clone(),
                session: None,
                profiles: Vec::new(),
            },
            places: ClaudeAddedFolderPlaces::of(&[], &self.spawn_environment, rules),
            allow_write: filesystem
                .allow_write
                .iter()
                .map(PathBuf::from)
                .chain(self.working_folders.iter().cloned())
                .collect(),
            deny_write,
        }
    }
}

fn path_text(path: &Path) -> io::Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or(io::ErrorKind::InvalidData.into())
}

impl ClaudeServerSandbox {
    /// Finish the policy with the live process's own reading. Its effective
    /// settings could also include repository grants, so use the sources.
    pub(crate) fn resolve(&self, reply: &ClaudeSettingsReply) -> io::Result<StdioSandbox> {
        if reply.errors.as_ref().is_some_and(|errors| {
            errors.0.iter().any(|row| {
                matches!(
                    row.path.as_deref().unwrap_or_default().split('.').next(),
                    Some("" | "sandbox" | "permissions")
                )
            })
        }) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let sources = claude_sandbox_sources(reply).map_err(io::Error::other)?;
        for source in &sources {
            for path in [
                &["sandbox"][..],
                &["sandbox", "network"],
                &["sandbox", "filesystem"],
                &["permissions"],
            ] {
                if find_claude_setting(source.settings, path)
                    .is_some_and(|value| !value.is_object())
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
        }
        let network = Network::from_sources(&sources)?;
        let managed_reads = managed_only(&sources, "filesystem", "allowManagedReadPathsOnly")?;
        let mut session = StdioSession {
            allow_write: self
                .allow_write
                .iter()
                .map(|path| path_text(path))
                .collect::<io::Result<_>>()?,
            deny_write: self.deny_write.clone(),
            allow_read: Vec::new(),
            deny_read: Vec::new(),
            allowed_domains: network.allowed_domains,
            denied_domains: network.denied_domains,
        };
        for source in &sources {
            self.add_paths(source, "denyWrite", &mut session.deny_write)?;
            self.add_paths(source, "denyRead", &mut session.deny_read)?;
            if !managed_reads || source.name == POLICY_SETTINGS_SOURCE {
                self.add_paths(source, "allowRead", &mut session.allow_read)?;
            }
        }
        let folders = placed_claude_folders(sources, &self.places).map_err(io::Error::other)?;
        for path in folders.into_iter().filter_map(|folder| folder.place) {
            session.allow_write.push(path_text(&path)?);
        }
        let mut command = self.command.clone();
        command.session = Some(Box::new(session));
        Ok(command)
    }

    fn add_paths(
        &self,
        source: &ClaudeSandboxSource<'_>,
        key: &str,
        paths: &mut Vec<String>,
    ) -> io::Result<()> {
        let Some(list) = find_claude_setting(source.settings, &["sandbox", "filesystem", key])
        else {
            return Ok(());
        };
        for entry in list.as_array().ok_or(io::ErrorKind::InvalidData)? {
            let entry = entry
                .as_str()
                .filter(|s| !s.is_empty() && !s.contains('\0'))
                .ok_or(io::ErrorKind::InvalidData)?;
            // An unplaced grant opens nothing. A restriction with an unknown
            // location must instead keep this server from starting.
            let entry = if key == "allowRead" {
                entry
            } else {
                entry
                    .strip_suffix("/**")
                    .filter(|s| !s.is_empty())
                    .unwrap_or(entry)
            };
            match self
                .places
                .resolve(entry, source.name, SessionAddedFolderReach::CommandsOnly)
            {
                Some(path) => paths.push(path_text(&path)?),
                None if key == "allowRead" => {}
                None => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        Ok(())
    }
}

/// A broker installs the whole filesystem policy at startup. Include every
/// path in its identity, even when two commands share a working directory.
#[derive(Clone, Eq, PartialEq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Filesystem {
    allow_write: Vec<PathBuf>,
    deny_write: Vec<PathBuf>,
    allow_read: Vec<PathBuf>,
    deny_read: Vec<PathBuf>,
    credentials: Vec<PathBuf>,
}

impl Filesystem {
    /// Consume only the resolved rules. The caller still needs the input kind
    /// to pass the step frame or preserve the server's pipe.
    pub(super) async fn prepare(
        request: &mut SandboxRequest,
        tools: PathBuf,
    ) -> io::Result<(Self, Option<Network>)> {
        let root = &request.working_folder;
        let mut filesystem = Self {
            allow_write: vec![root.clone(), request.temporary_folder.clone()],
            deny_write: vec![tools],
            allow_read: Vec::new(),
            deny_read: Vec::new(),
            credentials: Vec::new(),
        };
        let mut network = None;
        if let SandboxInput::Stdio {
            deny_paths,
            session,
            ..
        } = &mut request.input
        {
            filesystem
                .credentials
                .extend(deny_paths.iter().map(|deny| deny.path.clone()));
            let git = root.join(GIT_ENTRY_NAME);
            match tokio::fs::symlink_metadata(&git).await {
                Ok(entry) if !entry.is_dir() => filesystem.deny_write.push(git),
                Ok(_) => filesystem
                    .deny_write
                    .extend([git.join("hooks"), git.join("config")]),
                Err(error) if is_missing_entry(&error) => {}
                Err(error) => return Err(error),
            }
            let session_server = session.is_some();
            if let Some(session) = session.take() {
                for granted in session.allow_write.into_iter().map(PathBuf::from) {
                    // A linked checkout also reads the main checkout's local settings.
                    if granted.ends_with(GIT_ENTRY_NAME)
                        && let Some(main) = granted.parent()
                    {
                        filesystem.deny_write.push(local_settings_path(main));
                    }
                    if granted != *root {
                        filesystem.allow_write.push(granted);
                    }
                }
                filesystem
                    .deny_write
                    .extend(session.deny_write.into_iter().map(PathBuf::from));
                filesystem.allow_read = session.allow_read.into_iter().map(PathBuf::from).collect();
                filesystem.deny_read = session.deny_read.into_iter().map(PathBuf::from).collect();
                network = Some(Network {
                    allowed_domains: session.allowed_domains,
                    denied_domains: session.denied_domains,
                });
            }
            for folder in root.ancestors() {
                filesystem.deny_write.extend([
                    settings_path(folder, CLAUDE_SHARED_SETTINGS_FILE),
                    local_settings_path(folder),
                ]);
                if !session_server {
                    break;
                }
                let config = folder.join(CLAUDE_SHARED_SETTINGS_FILE[0]);
                filesystem
                    .deny_write
                    .extend([config.join("agents"), config.join("commands")]);
            }
        }
        for paths in [
            &filesystem.allow_write,
            &filesystem.deny_write,
            &filesystem.allow_read,
            &filesystem.deny_read,
            &filesystem.credentials,
        ] {
            if paths.iter().any(|path| {
                !path.is_absolute() || path.to_str().is_none_or(|path| path.contains('\0'))
            }) {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        Ok((filesystem, network))
    }
}
