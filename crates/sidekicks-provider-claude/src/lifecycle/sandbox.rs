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
use sidekicks_platforms::{ChildTree, PathRules, PerSystem, RUNNING_ARCH, Spawner, command_shell};
use sidekicks_provider::driver::child_records::{
    DaemonChildRecords, SPAWN_NONCE_ENVIRONMENT_NAME, spawn_recorded_child,
};
use sidekicks_provider::driver::command_sandbox::stdio::{
    SandboxPipes, StdioSandbox, TerminalSandbox,
};
use sidekicks_provider::driver::command_sandbox::{
    BrokerOverlay, GuestStepServices, SandboxCommand, SandboxInput, SandboxRequest, StepCommands,
    TEMPORARY_FOLDER_VARIABLES, sandbox_environment,
};
use sidekicks_provider::driver::mcp_server::resources::McpProgramSandbox;
use sidekicks_provider::spawn_environment::append_sandbox_programs;
use sidekicks_std::missing_entry::is_missing_entry;
use sidekicks_store::data_folder::tools_folder;
use sidekicks_workspace::git::GIT_ENTRY_NAME;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::time::timeout;

use super::ClaudeDriver;
use crate::command_shape::CLAUDE_SHELL_PREFIX_COMMAND;
use crate::descriptor::DESCRIPTOR;
use crate::session::rules::{CLAUDE_SHARED_SETTINGS_FILE, local_settings_path, settings_path};
use crate::session::settings_file::{
    ClaudeSettingsFiles, find_claude_setting, read_claude_managed_settings,
    read_claude_settings_file, refuse_unread_settings,
};
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;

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
        let managed_only = managed
            .find(
                &["sandbox", "network", "allowManagedDomainsOnly"],
                Value::as_bool,
            )
            .is_some_and(|setting| setting.value);
        refuse_unread_settings(managed.failures)?;
        let user = read_claude_settings_file(settings_file).await?;
        let domains = |name: &str| {
            let mut domains = Vec::<String>::new();
            for settings in managed.files.iter().map(|(_, settings)| settings).chain(
                user.iter()
                    .filter(|_| !managed_only || name == "deniedDomains"),
            ) {
                if let Some(values) = find_claude_setting(settings, &["sandbox", "network", name]) {
                    domains.extend(serde_json::from_value::<Vec<String>>(values.clone())?);
                }
            }
            domains.sort();
            domains.dedup();
            Ok::<_, serde_json::Error>(domains)
        };
        Ok(Self {
            allowed_domains: domains("allowedDomains")?,
            denied_domains: domains("deniedDomains")?,
        })
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct SandboxPolicy {
    network: Network,
    roots: Option<(PathBuf, PathBuf)>,
}

/// The live proxies owned by this driver.
pub(super) struct Sandboxes {
    records: Arc<dyn DaemonChildRecords>,
    runtimes: Mutex<HashMap<SandboxPolicy, Weak<Runtime>>>,
}

impl Sandboxes {
    /// Uses the same child records as the driver's other processes.
    pub(super) fn new(records: Arc<dyn DaemonChildRecords>) -> Self {
        Self {
            records,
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
    /// A second server copy inherits the same root and credential exclusions as the live leg.
    pub(crate) fn resource_sandbox(&self, legs: &ClaudeSpawnBoundLegs) -> McpProgramSandbox {
        McpProgramSandbox {
            working_folder: legs.working_directory.clone(),
            guest_command: legs.guest.as_ref().and_then(|home| home.command.clone()),
            records: Arc::clone(&self.sandbox.records),
            deny_paths: legs.credential_deny_paths.clone(),
        }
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
        selected_shell(&self.sources.base_environment.snapshot())
    }

    fn sandbox_command(
        &self,
        request: SandboxRequest,
    ) -> BoxFuture<'_, Result<SandboxCommand, SandboxError>> {
        Box::pin(async move {
            let program = self.sources.ports.bun_program.require_port()?;
            self.sandbox
                .wrap(
                    request,
                    self.sources.person_settings_file(None).await,
                    self.sources.base_environment.snapshot(),
                    self.sources.spawner.clone(),
                    tools_folder(&self.sources.data_folder),
                    program.as_ref(),
                )
                .await
        })
    }
}

struct GuestSteps {
    services: GuestStepServices,
    sandbox: Sandboxes,
}

/// Builds the command sandbox over the distribution's own settings and runtime.
pub fn guest_steps(services: GuestStepServices) -> Arc<dyn StepCommands> {
    Arc::new(GuestSteps {
        sandbox: Sandboxes::new(Arc::clone(&services.records)),
        services,
    })
}

impl StepCommands for GuestSteps {
    fn command_shell(&self) -> io::Result<PathBuf> {
        selected_shell(&self.services.environment.snapshot())
    }

    fn sandbox_command(
        &self,
        request: SandboxRequest,
    ) -> BoxFuture<'_, Result<SandboxCommand, SandboxError>> {
        let services = &self.services;
        Box::pin(async move {
            let environment = services.environment.snapshot();
            let files = crate::mcp::config::ClaudePersonConfigFiles::resolve(
                &environment,
                &services.home_folder,
            )
            .await;
            self.sandbox
                .wrap(
                    request,
                    files.user_settings,
                    environment,
                    services.spawner.clone(),
                    tools_folder(&services.data_folder),
                    services.bun.as_ref(),
                )
                .await
        })
    }
}

impl Sandboxes {
    async fn wrap(
        &self,
        mut request: SandboxRequest,
        settings_file: PathBuf,
        environment: Arc<[(String, String)]>,
        spawner: Spawner,
        tools: PathBuf,
        program: &dyn sidekicks_provider::port::bun_program::BunProgram,
    ) -> Result<SandboxCommand, SandboxError> {
        let is_server = matches!(request.input, SandboxInput::Stdio { .. });
        if is_server {
            request.environment = sandbox_environment(&environment);
        }
        let folders = spawner.sandbox_program_folders(DESCRIPTOR.command_sandbox_programs);
        append_sandbox_programs(&mut request.environment, &folders, PathRules::NATIVE);
        let policy = SandboxPolicy {
            network: Network::read(&settings_file).await?,
            roots: USES_BROKER.then(|| {
                (
                    request.working_folder.clone(),
                    request.temporary_folder.clone(),
                )
            }),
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
            timeout(WRAP_TIMEOUT, runtime.wrap(&policy.network, request, tools)).await?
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
        tools: PathBuf,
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
        let mut deny_write = vec![tools];
        let mut deny_read = Vec::new();
        if let SandboxInput::Stdio { deny_paths, .. } = &request.input {
            deny_read.extend(deny_paths.iter().map(|deny| &deny.path));
            let root = &request.working_folder;
            let git = root.join(GIT_ENTRY_NAME);
            match tokio::fs::symlink_metadata(&git).await {
                Ok(entry) if !entry.is_dir() => deny_write.push(git),
                Ok(_) => deny_write.extend([git.join("hooks"), git.join("config")]),
                Err(error) if is_missing_entry(&error) => {}
                Err(error) => return Err(error.into()),
            }
            deny_write.extend([
                settings_path(root, CLAUDE_SHARED_SETTINGS_FILE),
                local_settings_path(root),
            ]);
        }
        let wrapped = self
            .ask(json!({
                "network": network, "workingFolder": request.working_folder,
                "denyRead": deny_read, "denyWrite": deny_write,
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
