//! File boundaries for Claude Code commands and isolated workflow and terminal commands.

use std::io;
use std::path::PathBuf;

use serde::Serialize;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_provider::driver::command_sandbox::{SandboxInput, SandboxRequest};
use sidekicks_provider::git_folder::protected_set::ProtectedGitNames;
use sidekicks_std::missing_entry::is_missing_entry;
use sidekicks_workspace::git::GIT_ENTRY_NAME;

use crate::session::rules::{
    CLAUDE_SHARED_SETTINGS_FILE, ClaudeRulesError, local_settings_path, settings_path,
};
use crate::session::transport::control::ClaudeSandboxSettings;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::spawn::settings::compose_claude_sandbox_settings;

impl ClaudeSpawnBoundLegs {
    /// Re-read the checkout for a live permission change.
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
    /// Place the workflow or terminal protections on the machine executing the command.
    pub(super) async fn prepare(request: &SandboxRequest, tools: PathBuf) -> io::Result<Self> {
        let root = &request.working_folder;
        let mut filesystem = Self {
            allow_write: vec![root.clone(), request.temporary_folder.clone()],
            deny_write: vec![tools],
            allow_read: Vec::new(),
            deny_read: Vec::new(),
            credentials: Vec::new(),
        };
        if let SandboxInput::Stdio { deny_paths, .. } = &request.input {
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
            filesystem.deny_write.extend([
                settings_path(root, CLAUDE_SHARED_SETTINGS_FILE),
                local_settings_path(root),
            ]);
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
        Ok(filesystem)
    }
}
