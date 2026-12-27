//! Recorded launches with live pipes. Only a fixed helper starts directly. Its terminal
//! input or server command arrives after the launcher has entered the sandbox.

use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_platforms::wsl::{self, Operation, WslStream};
use sidekicks_platforms::{
    ChildEnd, ChildExit, ChildTree, PathRules, ProcessRecord, Spawner, pin_running_process,
    read_child_exit,
};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::watch;
use tokio::task::{JoinError, JoinHandle};

use super::{LOGIN_VARIABLES, SandboxCommand, SandboxInput, SandboxRequest, StepCommands};
use crate::child_ending::ChildEnds;
use crate::command::channel::guest::ChildRegistration;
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
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StdioHelper {
    /// A tool server whose entry arrives on the pipe.
    Server,
    /// A terminal that receives input only after a marked prompt.
    Terminal,
    /// The final child of a prefix, started by the pinned wrapper itself.
    Prefix,
}

/// Fixed inner mode that accepts a private frame before passing through provider stdin.
pub const PREFIX_TARGET: &str = "protected-stdio";

/// Only the trusted outer invocation, without the tool line or supplied environment.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefixCommand {
    /// The process holding the runtime lease, in the same namespace as the wrapper.
    pub(crate) owner: ProcessRecord,
    program: PathBuf,
    arguments: Vec<String>,
    environment: Vec<(String, String)>,
    folder: PathBuf,
}

impl PrefixCommand {
    /// The wrapper has no authority to add its own settings to this plan.
    pub(crate) fn command(&self) -> std::process::Command {
        let mut command = std::process::Command::new(&self.program);
        command
            .args(&self.arguments)
            .env_clear()
            .envs(self.environment.iter().map(|(key, value)| (key, value)))
            .current_dir(&self.folder);
        command
    }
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
pub fn apply_server_environment<K: AsRef<OsStr>, V: AsRef<OsStr>>(
    command: &mut std::process::Command,
    environment: impl IntoIterator<Item = (K, V)>,
) {
    command
        .envs(environment)
        .envs(std::env::vars_os().filter(|(name, _)| {
            !name.to_str().is_some_and(|name| {
                LOGIN_VARIABLES.contains(&PathRules::NATIVE.environment_name_key(name).as_ref())
            })
        }));
}

/// The session's file and network rules in the server's own place. Only resolved
/// entries cross into a guest, never a provider settings document. Keep path
/// spellings exact so a Windows host cannot compare Linux separators as aliases.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StdioSession {
    /// Working folders and additional grants from trusted settings.
    pub allow_write: Vec<String>,
    /// Protected locations inside writable folders.
    pub deny_write: Vec<String>,
    /// Exceptions to settings-based read denials.
    pub allow_read: Vec<String>,
    /// Locations closed to reads by the person or administrator.
    pub deny_read: Vec<String>,
    /// Hosts the proxy may reach.
    pub allowed_domains: Vec<String>,
    /// Hosts the proxy must refuse even when allowed by a broader rule.
    pub denied_domains: Vec<String>,
}

/// The sandbox in the place where the helper runs.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StdioSandbox {
    /// The daemon mode the driver must wrap.
    pub helper: StdioHelper,
    /// The run's writable root, independent of any directory in the server's entry.
    pub working_folder: PathBuf,
    /// The distribution's provider override, absent on a native start.
    pub guest_command: Option<String>,
    /// The protected locations on the machine running the server.
    pub deny_paths: Vec<CredentialDenyPath>,
    /// A live session's resolved rules, absent for a terminal or workflow.
    pub session: Option<Box<StdioSession>>,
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
            session: None,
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

    async fn wrap(
        &mut self,
        driver: &dyn StepCommands,
    ) -> io::Result<(SandboxCommand, tempfile::TempDir)> {
        let scratch = tokio::task::spawn_blocking(tempfile::tempdir).await??;
        let mode = match self.helper {
            StdioHelper::Server => STDIO_SERVER_MODE,
            StdioHelper::Terminal => TERMINAL_MODE,
            StdioHelper::Prefix => PREFIX_TARGET,
        };
        let plan = driver
            .sandbox_command(SandboxRequest {
                guest_command: self.guest_command.take(),
                argv: vec![std::env::current_exe()?.into_os_string(), mode.into()],
                working_folder: self.working_folder.clone(),
                temporary_folder: scratch.path().to_owned(),
                environment: Vec::new(),
                input: SandboxInput::Stdio {
                    deny_paths: std::mem::take(&mut self.deny_paths),
                    session: self.session.take(),
                    profiles: std::mem::take(&mut self.profiles),
                },
            })
            .await
            .map_err(io::Error::other)?;
        Ok((plan, scratch))
    }

    /// Keep preparation in the distribution that owns the wrapper. Its stream holds
    /// the runtime lease until the original wrapper ends, even across a main process exit.
    pub(crate) async fn prepare_prefix(
        self,
        provider: ProviderId,
        guest: Option<(&Spawner, &WslPlace)>,
        driver: &dyn StepCommands,
    ) -> io::Result<(PrefixCommand, Box<dyn Send>)> {
        if !matches!(self.helper, StdioHelper::Prefix) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if let Some((spawner, place)) = guest {
            let mut stream = wsl::observe(spawner, place, &LaunchStdio(provider))
                .await?
                .ok_or(io::ErrorKind::NotConnected)?;
            stream.reply(&self).await?;
            return Ok((stream.read_reply().await?, Box::new(stream)));
        }
        self.local_prefix(driver).await
    }

    /// A wrapper launches its own child and holds this stream for the sandbox lease.
    /// Other guest requests start the helper here and relay its actual pipes.
    pub(crate) async fn guest(
        stream: &mut WslStream,
        driver: &dyn StepCommands,
        spawner: &Spawner,
        records: &Arc<dyn DaemonChildRecords>,
    ) -> io::Result<Option<LocalSandbox<ChildRegistration>>> {
        let sandbox = stream.read_reply::<Self>().await?;
        if matches!(sandbox.helper, StdioHelper::Prefix) {
            let (command, _lease) = sandbox.local_prefix(driver).await?;
            stream.reply(&command).await?;
            return match stream.read_u8().await {
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
                _ => Err(io::ErrorKind::InvalidData.into()),
            };
        }
        sandbox
            .launch(driver, spawner, records, ChildRegistration::new)
            .await
            .map(Some)
    }

    /// Only the owning driver can select the runtime, helper path and trusted environment.
    async fn local_prefix(
        mut self,
        driver: &dyn StepCommands,
    ) -> io::Result<(PrefixCommand, Box<dyn Send>)> {
        if self.session.is_none() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let (plan, scratch) = self.wrap(driver).await?;
        if plan.input.is_some() || plan.overlay.is_some() || plan.lease.is_none() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let command = plan.command.as_std();
        let text = |arg: &OsStr| {
            arg.to_str()
                .map(str::to_owned)
                .ok_or(io::ErrorKind::InvalidData)
        };
        let owner = pin_running_process(std::process::id())?
            .ok_or(io::ErrorKind::NotConnected)?
            .record()?
            .ok_or(io::ErrorKind::NotConnected)?;
        let invocation = PrefixCommand {
            owner,
            program: command.get_program().into(),
            arguments: command.get_args().map(text).collect::<Result<_, _>>()?,
            environment: command
                .get_envs()
                .map(|(name, value)| {
                    Ok((text(name)?, text(value.ok_or(io::ErrorKind::InvalidData)?)?))
                })
                .collect::<io::Result<_>>()?,
            folder: self.working_folder,
        };
        Ok((invocation, Box::new((scratch, plan.lease))))
    }

    /// Starts the protected helper on the local spawner. A failed wrap or spawn refuses
    /// the helper without starting its command.
    pub(crate) async fn launch<Registration: Send + 'static>(
        mut self,
        driver: &dyn StepCommands,
        spawner: &Spawner,
        records: &Arc<dyn DaemonChildRecords>,
        register: impl FnOnce(u32) -> io::Result<Registration> + Send + 'static,
    ) -> io::Result<LocalSandbox<Registration>> {
        if matches!(self.helper, StdioHelper::Prefix) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let (
            SandboxCommand {
                mut command,
                input,
                overlay,
                lease,
            },
            scratch,
        ) = self.wrap(driver).await?;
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
