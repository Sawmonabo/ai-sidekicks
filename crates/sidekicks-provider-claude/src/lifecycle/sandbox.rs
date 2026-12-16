//! Share the runtime's network proxy across steps with the same list of domains. Brokers that
//! install write grants at initialization also keep a separate runtime for each set of roots.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Weak};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use sidekicks_contracts::platform::Arch;
use sidekicks_platforms::{ChildTree, PathRules, PerSystem, RUNNING_ARCH, Spawner, command_shell};
use sidekicks_provider::driver::child_records::{
    DaemonChildRecords, SPAWN_NONCE_ENVIRONMENT_NAME, spawn_recorded_child,
};
use sidekicks_provider::driver::command_sandbox::{
    BrokerOverlay, GuestStepServices, SandboxCommand, SandboxRequest, StepCommands,
};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::time::timeout;

use super::ClaudeDriver;
use crate::command_shape::CLAUDE_SHELL_PREFIX_COMMAND;
use crate::session::settings_file::{find_claude_setting, read_claude_settings_file};

type SandboxError = Box<dyn Error + Send + Sync>;

const WRAP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_WRAPPER_BYTES: u64 = 8 * 1024 * 1024;
const USES_BROKER: bool = *PerSystem {
    linux: false,
    macos: false,
    windows: true,
}
.native();

#[derive(Hash, PartialEq, Eq)]
struct SandboxPolicy {
    domains: Vec<String>,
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
                    services.bun.as_ref(),
                )
                .await
        })
    }
}

impl Sandboxes {
    async fn wrap(
        &self,
        request: SandboxRequest,
        settings_file: PathBuf,
        environment: Arc<[(String, String)]>,
        spawner: Spawner,
        program: &dyn sidekicks_provider::port::bun_program::BunProgram,
    ) -> Result<SandboxCommand, SandboxError> {
        let settings = read_claude_settings_file(&settings_file).await?;
        let mut domains: Vec<String> = settings
            .as_ref()
            .and_then(|settings| {
                find_claude_setting(settings, &["sandbox", "network", "allowedDomains"])
            })
            .map(|domains| serde_json::from_value(domains.clone()))
            .transpose()?
            .unwrap_or_default();
        domains.sort();
        domains.dedup();
        let policy = SandboxPolicy {
            domains,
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
            // Dropping an in-flight wrap must not abandon a spawn between intent and record.
            let runtime = tokio::spawn(start_runtime(bun, environment, records, spawner)).await??;
            let policy = SandboxPolicy {
                domains: policy.domains.clone(),
                roots: policy.roots,
            };
            runtimes.insert(policy, Arc::downgrade(&runtime));
            runtime
        };
        drop(runtimes);
        timeout(WRAP_TIMEOUT, runtime.wrap(&policy.domains, request)).await?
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
        domains: &[String],
        request: SandboxRequest,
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
                "allowedDomains": domains, "workingFolder": request.working_folder,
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
            let suffix = args[separator..]
                .iter()
                .map(OsString::from)
                .collect::<Vec<_>>();
            let overlay: BrokerOverlay = Box::new(move |command, nonce| {
                command
                    .arg("--env")
                    .arg(format!("{SPAWN_NONCE_ENVIRONMENT_NAME}={nonce}"))
                    .args(suffix);
            });
            let environment = request.environment.into_iter().collect::<BTreeMap<_, _>>();
            let input = request.input.map(|bytes| STANDARD.encode(bytes));
            let frame = serde_json::to_vec(
                &json!({"argv": argv, "environment": environment, "input": input}),
            )?;
            (Some(frame), Some(overlay))
        } else {
            command.args(args).envs(request.environment);
            (request.input, None)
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
    environment: Arc<[(String, String)]>,
    records: Arc<dyn DaemonChildRecords>,
    spawner: Spawner,
) -> Result<Arc<Runtime>, SandboxError> {
    let files = tokio::task::spawn_blocking(install_runtime).await??;
    let mut command = Command::new(bun);
    command
        .args(["--no-env-file", "--no-install"])
        .arg(&files.script)
        .current_dir(files.root.path())
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for name in [
        "PATH",
        "HOME",
        "USER",
        "USERPROFILE",
        "SYSTEMROOT",
        "WINDIR",
        "TEMP",
        "TMP",
        "TMPDIR",
        "COMSPEC",
        "PATHEXT",
        "LOCALAPPDATA",
        "APPDATA",
    ] {
        if let Some(value) = PathRules::NATIVE.environment_value(&environment, name) {
            command.env(name, value);
        }
    }
    let mut recorded =
        spawn_recorded_child(&spawner, &records, command, None, |_, _| Ok(())).await?;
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
    if !USES_BROKER {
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
