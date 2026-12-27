//! Recorded launches with live pipes. Only a fixed helper starts directly. Its terminal
//! input or server command arrives after the launcher has entered the sandbox.

use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_platforms::wsl::{self, Operation};
use sidekicks_platforms::{ChildEnd, ChildExit, ChildTree, PathRules, Spawner, read_child_exit};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::watch;
use tokio::task::{JoinError, JoinHandle};

use super::{LOGIN_VARIABLES, SandboxCommand, SandboxInput, SandboxRequest, StepCommands};
use crate::child_ending::ChildEnds;
use crate::driver::child_records::{DaemonChildRecords, spawn_recorded_child};
use crate::run::posture::{
    CURATED_CREDENTIAL_POLICY_REF, CredentialDenyPath, ExecutionPostureService,
};
use crate::wsl::GuestHome;

/// The helper the provider runs as the first process inside the sandbox.
pub const STDIO_SERVER_MODE: &str = "mcp-stdio";

/// Runs a PTY in the sandbox, including its startup scripts and job control.
pub const TERMINAL_MODE: &str = "sandbox-terminal";

/// The only programs a live sandbox may start directly.
#[derive(Clone, Serialize, Deserialize)]
pub enum StdioHelper {
    /// A tool server whose entry arrives on the pipe.
    Server,
    /// A terminal that receives input only after a marked prompt.
    Terminal,
}

/// Starts the named driver's protected helper in a distribution.
#[derive(Serialize, Deserialize)]
pub struct LaunchStdio(
    /// The driver whose policy must wrap the child.
    pub ProviderId,
);

impl Operation for LaunchStdio {
    const SERVICE: &'static str = "sandbox";
}

/// A provider's terminal policy, resolved on the same machine as its sandbox.
pub trait TerminalSandbox: Send + Sync {
    /// Starts the protected terminal helper. A failed setup must abort the open.
    fn sandbox_terminal(
        &self,
        working_folder: PathBuf,
        place: Option<Place>,
        records: Arc<dyn DaemonChildRecords>,
    ) -> BoxFuture<'_, io::Result<SandboxPipes>>;
}

/// The host's pipes and lifetime for a native or distribution sandbox.
pub struct SandboxPipes {
    /// The protected launcher in the session's process namespace.
    pub process_id: u32,
    /// The protected helper's input.
    pub input: Box<dyn AsyncWrite + Unpin + Send>,
    /// Its output, in order.
    pub output: Box<dyn AsyncRead + Unpin + Send>,
    /// The launcher's and helper's diagnostics.
    pub error: Box<dyn AsyncRead + Unpin + Send>,
    /// Dropping the last handle ends the sandbox tree.
    pub ends: Arc<ChildEnds>,
    /// Completes after the tree exits.
    pub exit: BoxFuture<'static, io::Result<ChildExit>>,
}

/// The local launch keeps its native pipes until the host or guest takes over the output.
pub(crate) struct LocalSandbox<Registration> {
    /// The recorded launcher's process id.
    pub(crate) process_id: u32,
    /// The caller's claim on the original child, taken before the reaper starts.
    pub(crate) registration: Registration,
    /// The protected helper's input.
    pub(crate) input: ChildStdin,
    /// The helper's output pipe.
    pub(crate) output: ChildStdout,
    /// The launcher's and helper's diagnostics.
    pub(crate) error: ChildStderr,
    /// Dropping the last handle ends the sandbox tree.
    pub(crate) ends: Arc<ChildEnds>,
    /// The recorded launcher's cleanup and exit.
    pub(crate) exit: JoinHandle<io::Result<ChildExit>>,
}

impl SandboxPipes {
    fn new(
        process_id: u32,
        input: impl AsyncWrite + Unpin + Send + 'static,
        output: impl AsyncRead + Unpin + Send + 'static,
        error: impl AsyncRead + Unpin + Send + 'static,
        ends: Arc<ChildEnds>,
        exit: impl Future<Output = Result<io::Result<ChildExit>, JoinError>> + Send + 'static,
    ) -> Self {
        Self {
            process_id,
            input: Box::new(input),
            output: Box::new(output),
            error: Box::new(error),
            ends,
            exit: Box::pin(async move { exit.await.map_err(io::Error::other)? }),
        }
    }
}

/// Applies the entry inside the sandbox. Preserve the launcher's proxy, nonce and scratch
/// variables while allowing a server to set its own login values, including its search path.
pub fn apply_server_environment(
    command: &mut std::process::Command,
    environment: Vec<(String, String)>,
) {
    command
        .envs(environment)
        .envs(std::env::vars_os().filter(|(name, _)| {
            !name.to_str().is_some_and(|name| {
                LOGIN_VARIABLES.contains(&PathRules::NATIVE.environment_name_key(name).as_ref())
            })
        }));
}

/// The sandbox in the place where the helper runs.
#[derive(Clone, Serialize, Deserialize)]
pub struct StdioSandbox {
    /// The daemon mode the driver must wrap.
    pub helper: StdioHelper,
    /// The run's writable root, independent of any directory in the server's entry.
    pub working_folder: PathBuf,
    /// The distribution's provider override, absent on a native start.
    pub guest_command: Option<String>,
    /// The protected locations on the machine running the server.
    pub deny_paths: Vec<CredentialDenyPath>,
    /// The personal profiles the driver resolved, in inheritance order.
    pub profiles: Vec<serde_json::Value>,
}

impl StdioSandbox {
    /// Resolves credential denials in the terminal's place. Personal profiles come from
    /// the provider's own read, without project grants.
    pub async fn terminal(
        working_folder: PathBuf,
        guest: Option<&GuestHome>,
        postures: &ExecutionPostureService,
        profiles: Vec<serde_json::Value>,
    ) -> io::Result<Self> {
        let deny_paths = match guest {
            Some(guest) => guest.deny_paths.clone(),
            None => {
                postures
                    .resolve_credential_policy(CURATED_CREDENTIAL_POLICY_REF)
                    .await
                    .map_err(io::Error::other)?
                    .deny_paths
            }
        };
        Ok(Self {
            helper: StdioHelper::Terminal,
            working_folder,
            guest_command: guest.and_then(|home| home.command.clone()),
            deny_paths,
            profiles,
        })
    }

    /// Keeps execution, recording and sandbox resources local to the selected machine.
    /// Fails if that machine cannot start its own protected helper.
    pub async fn connect(
        self,
        provider: ProviderId,
        place: Option<&WslPlace>,
        driver: &dyn StepCommands,
        spawner: &Spawner,
        records: &Arc<dyn DaemonChildRecords>,
    ) -> io::Result<SandboxPipes> {
        if let Some(place) = place {
            let mut stream = wsl::open(spawner, place, &LaunchStdio(provider)).await?;
            stream.reply(&self).await?;
            let child = crate::wsl::receive_child(stream).await?;
            Ok(SandboxPipes::new(
                child.process_id,
                child.input,
                child.output,
                child.error,
                child.ends,
                child.exit,
            ))
        } else {
            let child = self.launch(driver, spawner, records, |_| Ok(())).await?;
            Ok(SandboxPipes::new(
                child.process_id,
                child.input,
                child.output,
                child.error,
                child.ends,
                child.exit,
            ))
        }
    }

    /// Starts the protected helper on the local spawner. A failed wrap or spawn refuses
    /// the helper without starting its command.
    pub(crate) async fn launch<Registration: Send + 'static>(
        self,
        driver: &dyn StepCommands,
        spawner: &Spawner,
        records: &Arc<dyn DaemonChildRecords>,
        register: impl FnOnce(u32) -> io::Result<Registration> + Send + 'static,
    ) -> io::Result<LocalSandbox<Registration>> {
        let scratch = tokio::task::spawn_blocking(tempfile::tempdir).await??;
        let mode = match self.helper {
            StdioHelper::Server => STDIO_SERVER_MODE,
            StdioHelper::Terminal => TERMINAL_MODE,
        };
        let SandboxCommand {
            mut command,
            input,
            overlay,
            lease,
        } = driver
            .sandbox_command(SandboxRequest {
                guest_command: self.guest_command,
                argv: vec![std::env::current_exe()?.into_os_string(), mode.into()],
                working_folder: self.working_folder.clone(),
                temporary_folder: scratch.path().to_owned(),
                environment: Vec::new(),
                input: SandboxInput::Stdio {
                    deny_paths: self.deny_paths,
                    profiles: self.profiles,
                },
            })
            .await
            .map_err(io::Error::other)?;
        command
            .current_dir(self.working_folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let spawner = spawner.clone();
        let records = Arc::clone(records);
        // Once an intent is written, finish recording and install the reaper even if the
        // caller has stopped waiting. Dropping the returned handles then kills the tree.
        let mut server = tokio::spawn(async move {
            let mut recorded = spawn_recorded_child(
                &spawner,
                &records,
                command,
                None,
                None,
                move |command, intent| {
                    if let Some(overlay) = overlay {
                        overlay(command, intent.nonce());
                    }
                    Ok(())
                },
            )
            .await?;
            let process_id = recorded.child.id().expect("the child was recorded by id");
            let input = recorded.child.stdin().take().expect("piped input");
            let output = recorded.child.stdout().take().expect("piped output");
            let error = recorded.child.stderr().take().expect("piped diagnostics");
            let (ends, asked) = ChildEnds::new();
            // A failed registration still needs the reaper to end the tree and retire the record.
            let registration = register(process_id);
            let exit = tokio::spawn(async move {
                let mut tree = ChildTree::from_process(recorded.child);
                let end = wait_for_end(&mut tree, asked).await;
                if matches!(self.helper, StdioHelper::Terminal) {
                    // The helper normally closes its PTY before exiting. A canceled or
                    // blocked helper may still own a shell in a different session.
                    let ended = match end {
                        Ok(None) => tree.end_tree().await,
                        Ok(Some(_)) | Err(_) => tree.end_terminal_tree().await,
                    };
                    let detached = recorded.record.end_detached_jobs().await;
                    ended.and(detached).inspect_err(|error| {
                        tracing::warn!(
                            process_id,
                            kind = ?error.kind(),
                            "the terminal could not be cleaned up, keeping its recovery record"
                        );
                    })?;
                } else {
                    tree.end_tree().await?;
                }
                recorded.record.retire().await;
                drop(lease);
                tokio::task::spawn_blocking(move || scratch.close()).await??;
                Ok(read_child_exit(&tree.wait().await?, end?))
            });
            Ok::<_, io::Error>(LocalSandbox {
                process_id,
                registration: registration?,
                input,
                output,
                error,
                ends: Arc::new(ends),
                exit,
            })
        })
        .await??;
        if let Some(prefix) = input {
            server.input.write_all(&prefix).await?;
        }
        Ok(server)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl TerminalSandbox for crate::driver::contract::MockProviderDriver {
    fn sandbox_terminal(
        &self,
        _working_folder: PathBuf,
        _place: Option<Place>,
        _records: Arc<dyn DaemonChildRecords>,
    ) -> BoxFuture<'_, io::Result<SandboxPipes>> {
        Box::pin(async { Err(io::ErrorKind::Unsupported.into()) })
    }
}

async fn wait_for_end(
    tree: &mut ChildTree,
    mut asked: watch::Receiver<Option<ChildEnd>>,
) -> io::Result<Option<ChildEnd>> {
    let mut end = None;
    loop {
        tokio::select! {
            result = tree.wait_for_exit() => return result.map(|()| end),
            changed = asked.changed() => {
                end = changed.ok().and_then(|()| *asked.borrow_and_update());
                if end != Some(ChildEnd::Stop) {
                    return Ok(Some(ChildEnd::Kill));
                }
                tree.ask_tree_to_stop().await?;
            }
        }
    }
}
