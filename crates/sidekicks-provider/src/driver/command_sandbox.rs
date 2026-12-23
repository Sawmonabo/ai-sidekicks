//! The command a workflow asks its session's driver to launch in the provider's sandbox.

use std::error::Error;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_platforms::PathRules;
use tokio::process::Command;

use crate::run::posture::CredentialDenyPath;

pub mod stdio;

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
    /// The only writable root besides the working folder.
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
