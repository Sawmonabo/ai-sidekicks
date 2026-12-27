//! The provider's command sandbox, its availability and the workflow commands it can run.

use std::error::Error;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::redaction::sanitize_failure_reason;
use sidekicks_platforms::PathRules;
use tokio::process::Command;

use crate::driver::contract::error::bound_provider_words;
use crate::driver::session_control::permission_level_not_offered;
use crate::run::posture::CredentialDenyPath;

pub mod stdio;

/// A bounded, shareable account of why the provider could not start its sandbox.
pub type SandboxRefusal = FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>;

/// The same refusal applies whether the account check or the actual start reported it.
pub fn sandbox_not_offered(reason: &SandboxRefusal) -> DomainError {
    let mut refusal = permission_level_not_offered(PermissionLevel::Sandboxed);
    reason.as_str().clone_into(&mut refusal.message);
    refusal
}

/// What the provider reports about sandboxed commands on the selected machine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SandboxReadiness {
    /// The provider has no command sandbox on this system.
    Unsupported,
    /// The provider confirmed that its sandbox can run.
    Ready,
    /// The provider refused to start its sandbox and gave this reason.
    Refused(SandboxRefusal),
    /// The read failed. A failed read says nothing about whether the sandbox runs.
    #[default]
    Unread,
}

impl SandboxReadiness {
    /// Carry a provider refusal to the level picker and the level-change refusal alike.
    pub fn refused(words: &str) -> Self {
        let reason = sanitize_failure_reason(words.trim(), PROVIDER_FAILURE_DETAIL_MAX_LEN);
        bound_provider_words(&reason).map_or(Self::Unread, Self::Refused)
    }

    /// Whether the system has a sandbox, even if the provider cannot start it right now.
    pub const fn is_supported(&self) -> bool {
        !matches!(self, Self::Unsupported)
    }

    /// Keep an unread choice selectable. The provider enforces the sandbox at launch.
    pub const fn is_selectable(&self) -> bool {
        matches!(self, Self::Ready | Self::Unread)
    }

    /// The refusal on a temporarily disabled level.
    pub fn reason(&self) -> Option<SandboxRefusal> {
        match self {
            Self::Refused(reason) => Some(reason.clone()),
            Self::Ready | Self::Unread | Self::Unsupported => None,
        }
    }

    /// Refuse a move to an unavailable sandbox in the same words shown in the picker.
    pub fn check(&self) -> Result<(), DomainError> {
        match self {
            Self::Ready | Self::Unread => Ok(()),
            Self::Unsupported => Err(permission_level_not_offered(PermissionLevel::Sandboxed)),
            Self::Refused(reason) => Err(sandbox_not_offered(reason)),
        }
    }
}

/// Shared services for one provider's commands in a distribution.
#[derive(Clone)]
pub struct GuestStepServices {
    /// The distribution's captured login environment.
    pub environment: sidekicks_platforms::LoginEnvironment,
    /// The distribution user's local home.
    pub home_folder: PathBuf,
    /// Sidekicks' local installation root.
    pub data_folder: PathBuf,
    /// The server that owns the command and its sandbox.
    pub spawner: sidekicks_platforms::Spawner,
    /// The child registry used for sandbox processes.
    pub records: Arc<dyn super::child_records::DaemonChildRecords>,
    /// The distribution's pinned runtime, installed on first use.
    pub bun: Arc<dyn crate::port::bun_program::BunProgram>,
}

/// What a workflow step asks its provider to run in the provider's own sandbox.
pub struct SandboxRequest {
    /// The configured distribution command, absent for a native launch.
    pub guest_command: Option<String>,
    /// The program and its arguments. A shell line carries variable references only.
    pub argv: Vec<OsString>,
    /// The working folder, writable.
    pub working_folder: PathBuf,
    /// The private writable folder for this command alone.
    pub temporary_folder: PathBuf,
    /// The run's environment and the step's own variables.
    pub environment: Vec<(String, String)>,
    /// A complete input or a pipe the server keeps open across calls.
    pub input: SandboxInput,
}

/// The broker can buffer a step's input, while a tool server needs a live standard input.
pub enum SandboxInput {
    /// The step consumes this input up to EOF.
    Step(Option<Vec<u8>>),
    /// The server starts inside the sandbox with the session's credential paths closed.
    Stdio {
        /// Credential locations on the machine running this child.
        deny_paths: Vec<CredentialDenyPath>,
        /// Session rules the provider resolved before the server could start.
        session: Option<Box<stdio::StdioSession>>,
        /// The driver's own personal settings, without project grants.
        profiles: Vec<serde_json::Value>,
    },
}

/// Writes a broker's inherited child nonce before the protected command.
pub type BrokerOverlay = Box<dyn FnOnce(&mut Command, &str) + Send>;

/// A provider's protected command. The caller starts it through the recorded spawn.
pub struct SandboxCommand {
    /// The command to record and start.
    pub command: Command,
    /// The step's private input, including any provider framing.
    pub input: Option<Vec<u8>>,
    /// Finishes the broker's arguments when the broker creates a fresh environment.
    pub overlay: Option<BrokerOverlay>,
    /// Keeps the provider's network proxy alive until this process ends.
    pub lease: Option<Arc<dyn Send + Sync>>,
}

/// The shell and sandbox a provider supplies for workflow commands.
pub trait StepCommands: Send + Sync {
    /// The shell this provider starts a command in, failing if its selection cannot be read.
    fn command_shell(&self) -> io::Result<PathBuf>;

    /// Wraps the exact argument list. A wrapper failure must prevent the launch.
    fn sandbox_command(
        &self,
        request: SandboxRequest,
    ) -> BoxFuture<'_, Result<SandboxCommand, Box<dyn Error + Send + Sync>>>;
}

/// Every spelling a sandboxed program can use to find its own scratch folder.
pub const TEMPORARY_FOLDER_VARIABLES: [&str; 3] = ["TMPDIR", "TMP", "TEMP"];

const LOGIN_VARIABLES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "USERPROFILE",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "LOCALAPPDATA",
    "APPDATA",
];

/// Only login values the sandbox launcher needs. The server's own variables are applied
/// inside the sandbox so they cannot change which programs or libraries launch it.
pub fn sandbox_environment(environment: &[(String, String)]) -> Vec<(String, String)> {
    LOGIN_VARIABLES
        .iter()
        .copied()
        .chain(TEMPORARY_FOLDER_VARIABLES)
        .filter_map(|name| {
            PathRules::NATIVE
                .environment_value(environment, name)
                .map(|value| (name.to_owned(), value.to_owned()))
        })
        .collect()
}

#[cfg(any(test, feature = "test-support"))]
impl StepCommands for super::contract::MockProviderDriver {
    fn command_shell(&self) -> io::Result<PathBuf> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this test driver starts no shell",
        ))
    }

    fn sandbox_command(
        &self,
        _request: SandboxRequest,
    ) -> BoxFuture<'_, Result<SandboxCommand, Box<dyn Error + Send + Sync>>> {
        Box::pin(async {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this test driver starts no sandbox",
            )
            .into())
        })
    }
}
