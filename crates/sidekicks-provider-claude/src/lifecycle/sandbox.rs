//! Share the runtime's network proxy across steps with the same list of domains. Brokers that
//! install write grants at initialization also keep a separate runtime for each set of roots.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Weak};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::platform::Arch;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_platforms::{
    ChildTree, LoginEnvironment, PathRules, PerSystem, RUNNING_ARCH, Spawner, command_shell,
};
use sidekicks_provider::driver::DriverServices;
use sidekicks_provider::driver::child_records::{
    DaemonChildRecords, SPAWN_NONCE_ENVIRONMENT_NAME, spawn_recorded_child,
};
use sidekicks_provider::driver::command_sandbox::stdio::{
    SandboxPipes, StdioHelper, StdioSandbox, TerminalSandbox,
};
use sidekicks_provider::driver::command_sandbox::{
    BrokerOverlay, GuestStepServices, SandboxCommand, SandboxInput, SandboxRequest, StepCommands,
    TEMPORARY_FOLDER_VARIABLES, sandbox_environment,
};
use sidekicks_provider::driver::mcp_server::resources::McpProgramSandbox;
use sidekicks_provider::port::bun_program::BunProgram;
use sidekicks_provider::spawn_environment::append_sandbox_programs;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::data_folder::tools_folder;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::time::timeout;

use super::ClaudeDriver;
use crate::command_shape::CLAUDE_SHELL_PREFIX_COMMAND;
use crate::descriptor::DESCRIPTOR;
use crate::session::added_folders::ClaudeSandboxSource;
use crate::session::permissions::{ClaudePermissionSendTurn, hold_claude_permission_sends};
use crate::session::settings_file::{
    ClaudeSettingsFiles, find_claude_setting, read_claude_managed_settings,
    read_claude_settings_file, refuse_unread_settings,
};
use crate::session::state::LiveClaudeSession;
use crate::session::transport::control::{
    ClaudeSettingsReply, POLICY_SETTINGS_SOURCE, USER_SETTINGS_SOURCE,
};

mod filesystem;

use filesystem::Filesystem;

type SandboxError = Box<dyn Error + Send + Sync>;

const WRAP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_WRAPPER_BYTES: u64 = 8 * 1024 * 1024;
const USES_BROKER: bool = *PerSystem {
    linux: false,
    macos: false,
    windows: true,
}
.native();

#[derive(Clone, Hash, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Network {
    allowed_domains: Vec<String>,
    denied_domains: Vec<String>,
}

impl Network {
    // A repository cannot extend the sandbox. Only the user's and managed settings supply hosts.
    async fn read(settings_file: &Path) -> Result<Self, SandboxError> {
        let managed = match DESCRIPTOR.managed_settings_folder() {
            Some(folder) => read_claude_managed_settings(&folder).await,
            None => ClaudeSettingsFiles::default(),
        };
        refuse_unread_settings(managed.failures)?;
        let user = read_claude_settings_file(settings_file).await?;
        let sources: Vec<_> = managed
            .files
            .iter()
            .map(|(_, settings)| ClaudeSandboxSource {
                name: POLICY_SETTINGS_SOURCE,
                settings,
            })
            .chain(user.iter().map(|settings| ClaudeSandboxSource {
                name: USER_SETTINGS_SOURCE,
                settings,
            }))
            .collect();
        Ok(Self::from_sources(&sources)?)
    }

    fn from_sources(sources: &[ClaudeSandboxSource<'_>]) -> io::Result<Self> {
        // A managed-only policy excludes the user's network grants, never
        // their denials. The proxy enforces denials before broader grants.
        let managed_only = managed_only(sources, "network", "allowManagedDomainsOnly")?;
        let domains = |name: &str| {
            let mut domains = Vec::new();
            for source in sources {
                if managed_only && source.name != POLICY_SETTINGS_SOURCE && name == "allowedDomains"
                {
                    continue;
                }
                if let Some(values) =
                    find_claude_setting(source.settings, &["sandbox", "network", name])
                {
                    let entries = values.as_array().ok_or(io::ErrorKind::InvalidData)?;
                    for entry in entries {
                        let host = entry
                            .as_str()
                            .filter(|name| !name.is_empty() && !name.contains('\0'))
                            .ok_or(io::ErrorKind::InvalidData)?;
                        domains.push(host.to_owned());
                    }
                }
            }
            domains.sort();
            domains.dedup();
            Ok::<_, io::Error>(domains)
        };
        Ok(Self {
            allowed_domains: domains("allowedDomains")?,
            denied_domains: domains("deniedDomains")?,
        })
    }
}

fn managed_only(sources: &[ClaudeSandboxSource<'_>], section: &str, key: &str) -> io::Result<bool> {
    let value = sources
        .iter()
        .rev()
        .filter(|source| source.name == POLICY_SETTINGS_SOURCE)
        .find_map(|source| find_claude_setting(source.settings, &["sandbox", section, key]));
    match value {
        Some(value) => value.as_bool().ok_or(io::ErrorKind::InvalidData.into()),
        None => Ok(false),
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct SandboxPolicy {
    network: Network,
    filesystem: Option<Filesystem>,
}

enum RuntimeProgram {
    Local(Arc<PortRegistration<Arc<dyn BunProgram>>>),
    Guest(Arc<dyn BunProgram>),
}

/// The live proxies owned by this driver.
pub(super) struct Sandboxes {
    program: RuntimeProgram,
    environment: LoginEnvironment,
    home: PathBuf,
    tools: PathBuf,
    spawner: Spawner,
    records: Arc<dyn DaemonChildRecords>,
    runtimes: Mutex<HashMap<SandboxPolicy, Weak<Runtime>>>,
}

impl Sandboxes {
    /// Uses the same child records as the driver's other processes.
    pub(super) fn new(services: &DriverServices) -> Self {
        Self {
            program: RuntimeProgram::Local(Arc::clone(&services.ports.bun_program)),
            environment: services.base_environment.clone(),
            home: services.home_folder.clone(),
            tools: tools_folder(&services.data_folder),
            spawner: services.spawner.clone(),
            records: Arc::clone(&services.child_records),
            runtimes: Mutex::default(),
        }
    }
}

fn selected_shell(environment: &[(String, String)]) -> io::Result<PathBuf> {
    match PathRules::NATIVE
        .environment_value(environment, CLAUDE_SHELL_PREFIX_COMMAND.shell_variable)
    {
        Some(shell) if !shell.is_empty() => Ok(PathBuf::from(shell)),
        _ => command_shell(),
    }
}

impl ClaudeDriver {
    /// Resolve the private copy under one permission turn, with the same
    /// settings and service rules as a provider-launched server.
    pub(crate) async fn resource_sandbox(
        &self,
        live: &LiveClaudeSession,
    ) -> io::Result<McpProgramSandbox> {
        let turn = hold_claude_permission_sends(live.session_id).await;
        let (sandbox, reply) = live
            .current_program_settings(&turn, StdioHelper::Server)
            .await?;
        Ok(McpProgramSandbox {
            command: sandbox.resolve(reply)?,
            records: Arc::clone(&self.sandbox.records),
        })
    }
}

impl LiveClaudeSession {
    /// Share the permission turn's settings read across a policy change and
    /// any other consumers of this process's current sandbox.
    pub(crate) async fn current_program_settings<'a>(
        &self,
        turn: &'a ClaudePermissionSendTurn,
        helper: StdioHelper,
    ) -> io::Result<(filesystem::ClaudeServerSandbox, &'a ClaudeSettingsReply)> {
        let legs = &self.spawn_bound_legs;
        // During a level relaxation the original sandbox stays in force for the
        // provider's protected prefix. A separate resource launch uses its own level.
        let posture = lock(&self.settings)
            .execution_posture
            .clone()
            .filter(|posture| posture.permission_level() == PermissionLevel::Sandboxed)
            .or_else(|| {
                (helper == StdioHelper::Prefix && self.launch_held.protects_programs())
                    .then(|| legs.execution_posture.clone())
                    .flatten()
            })
            .ok_or(io::ErrorKind::PermissionDenied)?;
        let flags = legs
            .live_sandbox(&posture)
            .await
            .map_err(io::Error::other)?;
        let settings = turn.settings(self).await.map_err(io::Error::other)?;
        Ok((legs.server_sandbox(helper, &flags.filesystem), settings))
    }
}

impl TerminalSandbox for ClaudeDriver {
    fn sandbox_terminal(
        &self,
        working_folder: PathBuf,
        place: Option<Place>,
        records: Arc<dyn DaemonChildRecords>,
    ) -> BoxFuture<'_, io::Result<SandboxPipes>> {
        Box::pin(async move {
            let spawner = &self.sources.spawner;
            let guest = match sidekicks_workspace::wsl::distribution_place(place.as_ref()) {
                Some(place) => Some(
                    sidekicks_provider::wsl::account_guest(
                        spawner,
                        &self.sources.command_search,
                        &DESCRIPTOR,
                        place,
                        None,
                    )
                    .await
                    .map_err(io::Error::other)?,
                ),
                None => None,
            };
            StdioSandbox::terminal(
                working_folder,
                guest.as_deref(),
                &self.sources.execution_postures,
                Vec::new(),
            )
            .await?
            .connect(
                DESCRIPTOR.provider_id(),
                guest.as_ref().map(|home| &home.place),
                self,
                spawner,
                &records,
            )
            .await
        })
    }
}

impl StepCommands for ClaudeDriver {
    fn command_shell(&self) -> io::Result<PathBuf> {
        self.sandbox.command_shell()
    }

    fn sandbox_command(
        &self,
        request: SandboxRequest,
    ) -> BoxFuture<'_, Result<SandboxCommand, SandboxError>> {
        self.sandbox.sandbox_command(request)
    }
}

/// Builds the command sandbox over the distribution's own settings and runtime.
pub fn guest_steps(services: GuestStepServices) -> Arc<dyn StepCommands> {
    Arc::new(Sandboxes {
        program: RuntimeProgram::Guest(services.bun),
        environment: services.environment,
        home: services.home_folder,
        tools: tools_folder(&services.data_folder),
        spawner: services.spawner,
        records: services.records,
        runtimes: Mutex::default(),
    })
}

impl StepCommands for Sandboxes {
    fn command_shell(&self) -> io::Result<PathBuf> {
        selected_shell(&self.environment.snapshot())
    }

    fn sandbox_command(
        &self,
        request: SandboxRequest,
    ) -> BoxFuture<'_, Result<SandboxCommand, SandboxError>> {
        Box::pin(async move {
            let program = match &self.program {
                RuntimeProgram::Local(port) => port.require_port()?,
                RuntimeProgram::Guest(program) => program,
            };
            let environment = self.environment.snapshot();
            self.wrap(request, environment, program.as_ref()).await
        })
    }
}

impl Sandboxes {
    async fn wrap(
        &self,
        mut request: SandboxRequest,
        environment: Arc<[(String, String)]>,
        program: &dyn BunProgram,
    ) -> Result<SandboxCommand, SandboxError> {
        let spawner = &self.spawner;
        let is_server = matches!(request.input, SandboxInput::Stdio { .. });
        if is_server {
            request.environment = sandbox_environment(&environment);
        }
        let folders = spawner.sandbox_program_folders(DESCRIPTOR.command_sandbox_programs);
        append_sandbox_programs(&mut request.environment, &folders, PathRules::NATIVE);
        let (filesystem, network) = Filesystem::prepare(&mut request, self.tools.clone()).await?;
        let policy = SandboxPolicy {
            network: match network {
                Some(network) => network,
                None => {
                    let files = crate::mcp::config::ClaudePersonConfigFiles::resolve(
                        &environment,
                        &self.home,
                    )
                    .await;
                    Network::read(&files.user_settings).await?
                }
            },
            filesystem: USES_BROKER.then(|| filesystem.clone()),
        };
        let mut runtimes = self.runtimes.lock().await;
        runtimes.retain(|_, runtime| runtime.strong_count() != 0);
        let runtime = if let Some(live) = runtimes.get(&policy).and_then(Weak::upgrade) {
            live
        } else {
            let bun = timeout(WRAP_TIMEOUT, program.bun_program()).await??;
            let records = Arc::clone(&self.records);
            let mut launcher = sandbox_environment(&environment);
            append_sandbox_programs(&mut launcher, &folders, PathRules::NATIVE);
            // Dropping an in-flight wrap must not abandon a spawn between intent and record.
            let runtime = tokio::spawn(start_runtime(
                bun,
                launcher,
                records,
                spawner,
                !is_server && !USES_BROKER,
            ))
            .await??;
            runtimes.insert(policy.clone(), Arc::downgrade(&runtime));
            runtime
        };
        drop(runtimes);
        // An interrupted write would shut down the proxy other live servers still need.
        tokio::spawn(async move {
            timeout(
                WRAP_TIMEOUT,
                runtime.wrap(&policy.network, request, filesystem),
            )
            .await?
        })
        .await?
    }
}

struct Runtime {
    _shutdown: tokio::sync::oneshot::Sender<()>,
    pipes: Mutex<Option<(ChildStdin, BufReader<ChildStdout>)>>,
    broker: Option<PathBuf>,
    filter: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Wrapped {
    Command { argv: Vec<String> },
    Failed { error: String },
}

impl Runtime {
    async fn ask(&self, request: Value) -> Result<Vec<String>, SandboxError> {
        let mut pipes = self.pipes.lock().await;
        // A cancellation after the write closes this pair. A later command must never receive
        // the answer to a request that timed out.
        let (mut stdin, mut stdout) = pipes.take().ok_or("The sandbox runtime stopped.")?;
        let mut line = serde_json::to_vec(&request)?;
        line.push(b'\n');
        stdin.write_all(&line).await?;
        let mut reply = Vec::new();
        (&mut stdout)
            .take(MAX_WRAPPER_BYTES)
            .read_until(b'\n', &mut reply)
            .await?;
        if reply.last() != Some(&b'\n') {
            return Err("The sandbox runtime did not send a complete reply.".into());
        }
        let result = serde_json::from_slice::<Wrapped>(&reply)?;
        *pipes = Some((stdin, stdout));
        match result {
            Wrapped::Command { argv } => Ok(argv),
            Wrapped::Failed { error } => Err(error.into()),
        }
    }

    async fn wrap(
        self: Arc<Self>,
        network: &Network,
        request: SandboxRequest,
        filesystem: Filesystem,
    ) -> Result<SandboxCommand, SandboxError> {
        let argv = request
            .argv
            .iter()
            .map(|arg| arg.to_str().ok_or("A command argument is not text."))
            .collect::<Result<Vec<_>, _>>()?;
        let line = if self.broker.is_some() {
            None
        } else {
            let words = argv
                .iter()
                .map(|word| PathRules::Posix.quote_shell_word(word))
                .collect::<Result<Vec<_>, _>>()?;
            Some(format!("exec {}", words.join(" ")))
        };
        let wrapped = self
            .ask(json!({
                "network": network, "workingFolder": request.working_folder,
                "paths": filesystem,
                "temporaryFolder": request.temporary_folder, "command": line,
                "broker": self.broker, "filter": self.filter,
            }))
            .await?;
        let (program, args) = wrapped
            .split_first()
            .ok_or("The sandbox returned no program.")?;
        let mut command = Command::new(program);
        command.env_clear();
        let (input, overlay) = if self.broker.is_some() {
            let separator = args
                .iter()
                .position(|arg| arg == "--")
                .ok_or("The sandbox broker returned no command.")?;
            command.args(&args[..separator]);
            let (suffix, input) = match request.input {
                SandboxInput::Step(input) => {
                    let environment = request.environment.into_iter().collect::<BTreeMap<_, _>>();
                    let input = input.map(|bytes| STANDARD.encode(bytes));
                    let frame = serde_json::to_vec(
                        &json!({"argv": argv, "environment": environment, "input": input}),
                    )?;
                    (
                        args[separator..].iter().map(OsString::from).collect(),
                        Some(frame),
                    )
                }
                // The broker's step runner reads to EOF. The server helper consumes just its
                // startup frame, leaving the pipe open for the whole connection.
                SandboxInput::Stdio { .. } => {
                    let mut suffix = Vec::new();
                    for name in TEMPORARY_FOLDER_VARIABLES {
                        let mut value = OsString::from(format!("{name}="));
                        value.push(&request.temporary_folder);
                        suffix.extend([OsString::from("--env"), value]);
                    }
                    suffix.push(OsString::from("--"));
                    suffix.extend(request.argv);
                    (suffix, None)
                }
            };
            let overlay: BrokerOverlay = Box::new(move |command, nonce| {
                command
                    .arg("--env")
                    .arg(format!("{SPAWN_NONCE_ENVIRONMENT_NAME}={nonce}"))
                    .args(suffix);
            });
            (input, Some(overlay))
        } else {
            command.args(args).envs(request.environment);
            match request.input {
                SandboxInput::Step(input) => (input, None),
                SandboxInput::Stdio { .. } => {
                    for name in TEMPORARY_FOLDER_VARIABLES {
                        command.env(name, &request.temporary_folder);
                    }
                    (None, None)
                }
            }
        };
        command.env("CLAUDE_CODE_TMPDIR", request.temporary_folder);
        Ok(SandboxCommand {
            command,
            input,
            overlay,
            lease: Some(self),
        })
    }
}

async fn start_runtime(
    bun: PathBuf,
    environment: Vec<(String, String)>,
    records: Arc<dyn DaemonChildRecords>,
    spawner: Spawner,
    keep_warm: bool,
) -> Result<Arc<Runtime>, SandboxError> {
    let files = tokio::task::spawn_blocking(install_runtime).await??;
    let mut command = Command::new(bun);
    command
        .args(["--no-env-file", "--no-install"])
        .arg(&files.script)
        .current_dir(files.root.path())
        .env_clear()
        .envs(environment)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut recorded =
        spawn_recorded_child(&spawner, &records, command, None, None, |_, _| Ok(())).await?;
    let stdin = recorded
        .child
        .stdin()
        .take()
        .expect("the runtime's input is piped");
    let stdout = recorded
        .child
        .stdout()
        .take()
        .expect("the runtime's output is piped");
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    let runtime = Arc::new(Runtime {
        _shutdown: shutdown,
        pipes: Mutex::new(Some((stdin, BufReader::new(stdout)))),
        broker: files.broker,
        filter: files.filter,
    });
    // Give consecutive steps time to reuse the same proxy. A broker grants per-step
    // roots and must instead relinquish those grants as soon as its last child ends.
    if keep_warm {
        let keep_alive = Arc::clone(&runtime);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(keep_alive);
        });
    }
    tokio::spawn(async move {
        let mut tree = ChildTree::from_process(recorded.child);
        let exited = tokio::select! {
            _ = stopped => timeout(Duration::from_secs(5), tree.wait_for_exit()).await,
            exited = tree.wait_for_exit() => Ok(exited),
        };
        match exited {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "waiting for the workflow sandbox runtime failed");
            }
            Err(_) => {
                tracing::warn!("the workflow sandbox runtime did not stop after closing its input");
            }
        }
        if let Err(error) = tree.end_tree().await {
            tracing::error!(%error, "ending the workflow sandbox runtime failed");
        } else {
            recorded.record.retire().await;
        }
        match tokio::task::spawn_blocking(move || files.root.close()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "removing the workflow sandbox runtime failed");
            }
            Err(error) => tracing::warn!(%error, "removing the workflow sandbox runtime stopped"),
        }
    });
    Ok(runtime)
}

struct RuntimeFiles {
    root: TempDir,
    script: PathBuf,
    broker: Option<PathBuf>,
    filter: Option<PathBuf>,
}

fn install_runtime() -> io::Result<RuntimeFiles> {
    macro_rules! bundled {
        ($name:literal) => {
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../sidekicks-daemon/js/dist/",
                $name
            ))
        };
    }
    let root = tempfile::tempdir()?;
    let write = |name: &str, data: &[u8]| -> io::Result<PathBuf> {
        let path = root.path().join(name);
        std::fs::create_dir_all(path.parent().expect("the file is under the runtime folder"))?;
        std::fs::write(&path, data)?;
        Ok(path)
    };
    let script = write("dist/sandbox/worker.mjs", bundled!("workflow-sandbox.mjs"))?;
    write(
        "vendor/java-proxy-agent/srt-proxy-agent.jar",
        bundled!("sandbox/java-proxy-agent/srt-proxy-agent.jar"),
    )?;
    let filter = if *(PerSystem {
        linux: true,
        macos: false,
        windows: false,
    })
    .native()
    {
        Some(match RUNNING_ARCH {
            Arch::X64 => write(
                "vendor/seccomp/x64/apply-seccomp",
                bundled!("sandbox/seccomp/x64/apply-seccomp"),
            )?,
            Arch::Arm64 => write(
                "vendor/seccomp/arm64/apply-seccomp",
                bundled!("sandbox/seccomp/arm64/apply-seccomp"),
            )?,
        })
    } else {
        None
    };
    let broker = if USES_BROKER {
        Some(match RUNNING_ARCH {
            Arch::X64 => write(
                "vendor/srt-win/x64/srt-win.exe",
                bundled!("sandbox/srt-win/x64/srt-win.exe"),
            )?,
            Arch::Arm64 => write(
                "vendor/srt-win/arm64/srt-win.exe",
                bundled!("sandbox/srt-win/arm64/srt-win.exe"),
            )?,
        })
    } else {
        None
    };
    Ok(RuntimeFiles {
        root,
        script,
        broker,
        filter,
    })
}
