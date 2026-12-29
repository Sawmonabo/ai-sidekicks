//! A short Codex command the daemon runs to its end, for what it prints or for its exit and, when
//! it fails, Codex's words for why.

use std::io;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::{
    ChildTreeOutputError, PathRules, Spawner, read_bounded_to_end, read_child_exit,
    read_stderr_left_at_exit, read_stdout_left_at_exit,
};
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::command_sandbox::SandboxReadiness;
use sidekicks_provider::driver::contract::account::{ProviderSignOutProgress, WindowTurnReceipt};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::generation::PassAdmission;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::output_tail::{NO_OUTPUT, OutputTail, read_output_chunks};
use tokio::io::AsyncWriteExt as _;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

use self::child::{CodexChildStart, ScratchFolder, start_codex_child_tree, stop_codex_child_tree};
use crate::exec_turn::{ExecTurnEnd, read_exec_turn};
use crate::service::home::{CodexHomeKind, CodexServiceHome, resolve_codex_account_folders};
use crate::service::process::{
    CodexProcessLaunch, LaunchFolders, ServiceLaunchCheck, cancelled_by,
};
use crate::service::registry::home_exec_switches;
use crate::service::supervisor::start::compose_codex_native_launch;
use crate::service::supervisor::{CodexProgramResolver, CodexService, CodexServiceDependencies};
use crate::session::errors::CodexError;

pub(crate) mod catalog;
pub(crate) mod child;

/// The most a short command may print; the catalog dump, the largest, measured near 660 KB.
pub(crate) const CODEX_COMMAND_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// How long `codex debug models` may run: Codex bounds its models fetch at 5 s, and the command's
/// own start measured at most 119.5 ms over 20 signed-out runs.
const CODEX_CATALOG_READ_DEADLINE: Duration = Duration::from_millis(5_120);

/// How long a short command stopped past its deadline or its cap has to end before its tree is
/// killed: it holds nothing to save, so the wait only lets it end what it started.
const CODEX_COMMAND_STOP_GRACE: Duration = Duration::from_millis(500);

/// Why a short Codex command gave no output.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CodexCommandError {
    /// The command could not start.
    #[error("the Codex command could not start")]
    Start(#[source] io::Error),
    /// Its output, or its exit, could not be read.
    #[error("the Codex command's output or exit could not be read")]
    Wait(#[source] io::Error),
    /// It printed more than the cap.
    #[error("the Codex command printed more than {limit} bytes")]
    OutputTooLarge {
        /// The cap, in bytes.
        limit: usize,
    },
    /// Its deadline passed before it ended.
    #[error("the Codex command did not end within {deadline:?}")]
    DeadlinePassed {
        /// The deadline it was given.
        deadline: Duration,
        /// The timer or the spawner's deadline check.
        #[source]
        elapsed: Box<dyn std::error::Error + Send + Sync>,
    },
    /// Its tree could not be ended once past its deadline or its cap, or once its read failed.
    #[error("the Codex command could not be ended")]
    End(#[source] io::Error),
    /// It exited with a failure code.
    #[error("the Codex command exited with code {exit_code}")]
    Failed {
        /// The exit code, a Windows code read as its unsigned 32-bit value.
        exit_code: i64,
    },
    /// A signal ended it.
    #[error("the Codex command was ended by {signal}")]
    Signaled {
        /// The signal's name.
        signal: String,
    },
    /// What it printed is not UTF-8 text.
    #[error("the Codex command's output is not UTF-8 text")]
    NotText(#[source] std::string::FromUtf8Error),
    /// It ended in a failure and said why on its error output.
    #[error("{words}")]
    Refused {
        /// Codex's error output, its last stretch as a terminal shows it.
        words: String,
        /// The exit code or signal that ended it.
        #[source]
        exit: Box<CodexCommandError>,
    },
}

/// Runs a short Codex command to its end on `spawner`'s thread, leading a tree of its own, and
/// answers its standard output. Queueing, launch and output share one deadline. Fails with
/// [`CodexCommandError`] when it cannot start, prints past 16 MiB, outlives `until` (either of
/// which stops its whole tree, within [`CODEX_COMMAND_STOP_GRACE`] more), exits with a failure
/// code or a signal, or prints anything but UTF-8 text.
pub(crate) async fn run_codex_command(
    spawner: &Spawner,
    launch: CodexProcessLaunch,
    until: Instant,
    input: Option<Vec<u8>>,
) -> Result<String, CodexCommandError> {
    let events = launch.arguments.iter().any(|word| word == "exec")
        && launch.arguments.iter().any(|word| word == "--json");
    if let Some(guest) = launch.distribution.clone() {
        let deadline = until.saturating_duration_since(Instant::now());
        return timeout_at(
            until,
            read_distribution_command(spawner, &guest, launch, input, events),
        )
        .await
        .map_err(|elapsed| CodexCommandError::DeadlinePassed {
            deadline,
            elapsed: Box::new(elapsed),
        })?;
    }
    // Policy failures start with their load verdict. A later source excerpt
    // can fill the entire tail, so retain the diagnostic head for this command.
    let policy = launch
        .arguments
        .windows(3)
        .any(|args| args == ["execpolicy", "check", "--rules"]);
    let mut output = CommandOutput::default();
    let (status, stderr) = run_native_command(
        spawner,
        launch,
        until,
        NativeInput::Command(input),
        &mut output,
    )
    .await?;
    command_result(
        read_child_exit(&status, None),
        output.stdout,
        if policy {
            &stderr[..stderr.len().min(PROVIDER_FAILURE_DETAIL_MAX_LEN)]
        } else {
            &stderr
        },
        events,
    )
}

enum NativeInput<'a> {
    Command(Option<Vec<u8>>),
    Window(&'a mut ScratchFolder, &'a WindowTurnReceipt),
    Pass(&'a mut ScratchFolder, Vec<u8>, &'a PassAdmission),
}

/// A paid command's owner keeps its output through deadline and cancellation.
#[derive(Default)]
pub(crate) struct CommandOutput {
    stdout: Vec<u8>,
    read_to_exit: bool,
}

impl CommandOutput {
    /// A canceled read can end in the middle of a record, even one that parses.
    pub(crate) fn turn(&self) -> Option<ExecTurnEnd> {
        let bytes = &self.stdout[..self.stdout.len().min(CODEX_COMMAND_MAX_OUTPUT_BYTES)];
        let complete = if self.read_to_exit {
            bytes.len()
        } else {
            bytes
                .iter()
                .rposition(|&byte| byte == b'\n')
                .map_or(0, |end| end + 1)
        };
        read_exec_turn(&bytes[..complete])
    }
}

/// Keep the paid turn's output through stop and reap. Fails as the command does.
pub(crate) async fn run_codex_window_command(
    spawner: &Spawner,
    launch: CodexProcessLaunch,
    receipt: &WindowTurnReceipt,
    folder: &mut ScratchFolder,
    output: &mut CommandOutput,
) -> Result<(), CodexCommandError> {
    let (status, _) = run_native_command(
        spawner,
        launch,
        receipt.deadline(),
        NativeInput::Window(folder, receipt),
        output,
    )
    .await?;
    read_exit(read_child_exit(&status, None))
}

/// Run one native pass with the prompt on stdin. Preserve completed usage
/// separately from a failure or cancellation, including output drained at stop.
pub(crate) async fn run_codex_pass(
    spawner: &Spawner,
    launch: CodexProcessLaunch,
    until: Instant,
    folder: &mut ScratchFolder,
    prompt: Vec<u8>,
    admission: &PassAdmission,
) -> (Result<(), CodexCommandError>, Option<ExecTurnEnd>) {
    let mut output = CommandOutput::default();
    let result = run_native_command(
        spawner,
        launch,
        until,
        NativeInput::Pass(folder, prompt, admission),
        &mut output,
    )
    .await;
    let turn = output.turn();
    let ran = result.and_then(|(status, stderr)| {
        command_result(read_child_exit(&status, None), output.stdout, &stderr, true).map(drop)
    });
    (ran, turn)
}

async fn run_native_command(
    spawner: &Spawner,
    launch: CodexProcessLaunch,
    until: Instant,
    input: NativeInput<'_>,
    output: &mut CommandOutput,
) -> Result<(ExitStatus, Vec<u8>), CodexCommandError> {
    if launch.distribution.is_some() {
        return Err(CodexCommandError::Start(io::ErrorKind::InvalidInput.into()));
    }
    let deadline = until.saturating_duration_since(Instant::now());
    let cancel = launch.cancel.clone();
    let (input, paid, admission) = match input {
        NativeInput::Command(input) => (input, None, None),
        NativeInput::Window(folder, receipt) => (None, Some((folder, Some(receipt.clone()))), None),
        NativeInput::Pass(folder, prompt, admission) => {
            (Some(prompt), Some((folder, None)), Some(admission))
        }
    };
    let stdin = if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let (started, mut folder) = if let Some((folder, window)) = paid {
        let started = folder
            .start(spawner, launch, stdin, Stdio::piped(), until, window)
            .await;
        (started, Some(folder))
    } else {
        let starting = start_codex_child_tree(
            spawner,
            launch,
            stdin,
            Stdio::piped(),
            CodexChildStart::Until(until),
        );
        let started = timeout_at(until, starting).await.map_err(|elapsed| {
            CodexCommandError::DeadlinePassed {
                deadline,
                elapsed: Box::new(elapsed),
            }
        })?;
        (started, None)
    };
    let mut child = started.map_err(|error| {
        if error.kind() == io::ErrorKind::TimedOut && Instant::now() >= until {
            CodexCommandError::DeadlinePassed {
                deadline,
                elapsed: Box::new(error),
            }
        } else {
            CodexCommandError::Start(error)
        }
    })?;
    // A spawn can return after cancellation or the deadline. Check both before
    // polling the input writer and while waiting for the child to finish.
    let mut pipe = folder.as_ref().and_then(|_| child.take_stdout());
    let result = tokio::select! {
        biased;
        () = cancelled_by(cancel.as_ref()) => {
            Err(CodexCommandError::Wait(io::ErrorKind::Interrupted.into()))
        }
        () = tokio::time::sleep_until(until) => Err(CodexCommandError::DeadlinePassed {
            deadline,
            elapsed: Box::new(io::Error::from(io::ErrorKind::TimedOut)),
        }),
        ran = async {
            // A login may have changed while the command waited for its native spawn.
            if let Some(admission) = admission
                && !admission.admit().await
            {
                return Err(CodexCommandError::Wait(io::ErrorKind::Interrupted.into()));
            }
            if folder.is_some() {
                let stderr = child.read_output_into(
                    input, CODEX_COMMAND_MAX_OUTPUT_BYTES, &mut pipe, &mut output.stdout,
                ).await?;
                Ok((None, stderr))
            } else {
                let finished = child.wait_with_output(input, CODEX_COMMAND_MAX_OUTPUT_BYTES).await?;
                output.stdout = finished.stdout;
                Ok((Some(finished.status), finished.stderr))
            }
        }, if Instant::now() < until => ran,
    };
    let failure = match result {
        Ok((Some(status), stderr)) => return Ok((status, stderr)),
        Ok((None, stderr)) => {
            output.read_to_exit = true;
            // Keep the exited leader unreaped until every survivor in the
            // private tree has been stopped. Reap and read its status once.
            let status = child
                .end_tree_with_status()
                .await
                .map_err(CodexCommandError::End)?;
            folder.expect("a paid command owns its folder").reaped();
            return Ok((status, stderr));
        }
        Err(error) => error,
    };
    let stopped = stop_codex_child_tree(&mut child, CODEX_COMMAND_STOP_GRACE, || {
        if let Some(folder) = &mut folder {
            folder.reaped();
        }
    })
    .await;
    // A late child or one leaving during stop may already have printed its usage.
    if let Some(pipe) = &mut pipe
        && output.stdout.len() < CODEX_COMMAND_MAX_OUTPUT_BYTES
        && let Err(error) =
            read_stdout_left_at_exit(pipe, &mut output.stdout, CODEX_COMMAND_MAX_OUTPUT_BYTES).await
    {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "Codex's turn output could not be drained"
        );
    }
    stopped.map_err(CodexCommandError::End)?;
    Err(failure)
}

// The stream owns the Linux child tree. Dropping it on a failed read or timeout ends
// the tree in the distribution, including descendants still holding an output pipe.
async fn read_distribution_command(
    spawner: &Spawner,
    guest: &GuestHome,
    launch: CodexProcessLaunch,
    input: Option<Vec<u8>>,
    events: bool,
) -> Result<String, CodexCommandError> {
    let mut child = launch
        .launch_guest(spawner, guest, None)
        .await
        .map_err(CodexCommandError::Start)?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let write = async {
        if let Some(input) = input
            && let Err(error) = child.input.write_all(&input).await
            && error.kind() != io::ErrorKind::BrokenPipe
        {
            return Err(ChildTreeOutputError::Io(error));
        }
        drop(child.input);
        Ok(())
    };
    tokio::try_join!(
        write,
        read_bounded_to_end(
            Some(&mut child.output),
            &mut stdout,
            CODEX_COMMAND_MAX_OUTPUT_BYTES
        ),
        read_bounded_to_end(
            Some(&mut child.error),
            &mut stderr,
            CODEX_COMMAND_MAX_OUTPUT_BYTES
        ),
    )?;
    let status = child
        .exit
        .await
        .map_err(|error| CodexCommandError::Wait(error.into()))?
        .map_err(CodexCommandError::Wait)?;
    command_result(status, stdout, &stderr, events)
}

impl From<ChildTreeOutputError> for CodexCommandError {
    fn from(error: ChildTreeOutputError) -> Self {
        match error {
            ChildTreeOutputError::TooLarge { bound } => Self::OutputTooLarge { limit: bound },
            ChildTreeOutputError::Io(error) => Self::Wait(error),
        }
    }
}

fn command_result(
    status: sidekicks_platforms::ChildExit,
    stdout: Vec<u8>,
    stderr: &[u8],
    events: bool,
) -> Result<String, CodexCommandError> {
    if let Err(exit) = read_exit(status) {
        let mut tail = OutputTail::new();
        if events && let Some(message) = crate::exec_turn::read_exec_failure(&stdout) {
            tail.push(message.as_bytes());
        } else {
            tail.push(stderr);
        }
        return Err(with_error_output(exit, tail));
    }
    String::from_utf8(stdout).map_err(CodexCommandError::NotText)
}

/// Runs an offline sign-out on the original account folders through exit.
/// Fails on a changed selection, failed start, wait or unsuccessful exit.
pub(crate) async fn run_codex_command_to_exit(
    spawner: &Spawner,
    mut launch: CodexProcessLaunch,
    account: &ProviderAccountId,
    folders: &LaunchFolders,
    progress: &mut ProviderSignOutProgress,
) -> Result<(), CodexCommandError> {
    // An offline helper has no running service to withdraw a queued launch.
    let canceled = CancellationToken::new();
    let _cancel = canceled.clone().drop_guard();
    launch.check = Some(ServiceLaunchCheck {
        folders: folders.clone(),
        withdrawing: canceled,
        admission: None,
    });
    if let Some(guest) = launch.distribution.clone() {
        folders
            .verify_guest(spawner, &guest, account)
            .await
            .map_err(CodexCommandError::Start)?;
        let mut record = |dispatch| progress.guest_dispatch(dispatch);
        let mut child = launch
            .launch_guest(spawner, &guest, Some(&mut record))
            .await
            .map_err(CodexCommandError::Start)?;
        drop(child.input);
        drop(child.output);
        let mut tail = OutputTail::<PROVIDER_FAILURE_DETAIL_MAX_LEN>::new();
        read_output_chunks(
            &mut child.error,
            "the Codex command's error output",
            |chunk| {
                tail.push(chunk);
            },
        )
        .await;
        let status = child
            .exit
            .await
            .map_err(|error| CodexCommandError::Wait(error.into()))?
            .map_err(CodexCommandError::Wait)?;
        let result = read_sign_out_exit(status, progress);
        folders
            .verify_guest(spawner, &guest, account)
            .await
            .map_err(CodexCommandError::Wait)?;
        return result.map_err(|exit| with_error_output(exit, tail));
    }
    let (pending, dispatch) = progress.native_dispatch();
    let mut refused = false;
    let started = start_codex_child_tree(
        spawner,
        launch,
        Stdio::null(),
        Stdio::null(),
        CodexChildStart::Tracked {
            dispatch,
            deadline: None,
            window: None,
            refused: &mut refused,
        },
    )
    .await;
    drop(pending);
    if refused {
        progress.refused();
    }
    let mut child = started.map_err(CodexCommandError::Start)?;
    let mut error_output = child
        .take_stderr()
        .expect("the command's error output is piped");
    let mut tail = OutputTail::<PROVIDER_FAILURE_DETAIL_MAX_LEN>::new();
    // A process Codex leaves running can hold the pipe open past the command's exit.
    tokio::select! {
        () = read_output_chunks(&mut error_output, "the Codex command's error output", |chunk| {
            tail.push(chunk);
        }) => {}
        exited = child.wait_for_exit() => {
            exited.map_err(CodexCommandError::Wait)?;
            let mut left = Vec::new();
            if let Err(error) = read_stderr_left_at_exit(
                &mut error_output,
                &mut left,
                CODEX_COMMAND_MAX_OUTPUT_BYTES,
            ).await {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the Codex command's error output could not be read at exit"
                );
            }
            tail.push(&left);
        }
    }
    let status = child.wait().await.map_err(CodexCommandError::Wait)?;
    let result = read_sign_out_exit(read_child_exit(&status, None), progress);
    folders.verify().await.map_err(CodexCommandError::Wait)?;
    result.map_err(|exit| with_error_output(exit, tail))
}

fn with_error_output(
    exit: CodexCommandError,
    tail: OutputTail<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
) -> CodexCommandError {
    let words = tail.into_text();
    if words == NO_OUTPUT {
        exit
    } else {
        CodexCommandError::Refused {
            words,
            exit: Box::new(exit),
        }
    }
}

/// Runs the model dump on the same selection that supplied the executable.
pub(crate) async fn read_home_model_catalog(
    dependencies: &CodexServiceDependencies,
    executable: &ResolvedProviderExecutable,
    home: &CommandHome,
    payment: Option<&CancellationToken>,
    model_provider: Option<&str>,
) -> Result<String, CodexError> {
    let mut arguments = home_exec_switches(&home.target.kind);
    if let Some(provider) = model_provider {
        arguments.extend([
            "-c".to_owned(),
            crate::service::command_line::write_config_override(
                "model_provider",
                &serde_json::Value::from(provider),
            )?,
        ]);
    }
    arguments.extend(["debug".to_owned(), "models".to_owned()]);
    read_on_home(
        dependencies,
        executable,
        home,
        arguments,
        payment,
        |result| {
            result.map_err(|error| CodexError::Transport {
                detail: "Codex's model catalog could not be read.".to_owned(),
                cause: Some(Box::new(error)),
            })
        },
    )
    .await
}

// Both short reads belong to the original home. Check it again before accepting
// either a successful reading or a provider refusal.
async fn read_on_home<T>(
    dependencies: &CodexServiceDependencies,
    executable: &ResolvedProviderExecutable,
    home: &CommandHome,
    arguments: Vec<String>,
    payment: Option<&CancellationToken>,
    finish: impl FnOnce(Result<String, CodexCommandError>) -> Result<T, CodexError>,
) -> Result<T, CodexError> {
    let mut launch = compose_codex_native_launch(&dependencies.data_folder, executable, arguments)
        .await?
        .launch;
    launch.check = home.check.clone();
    launch.cancel = payment.cloned();
    let result = run_codex_command(
        &dependencies.spawner,
        launch,
        Instant::now() + CODEX_CATALOG_READ_DEADLINE,
        None,
    )
    .await;
    home.verify().await.map_err(CodexError::Driver)?;
    finish(result)
}

impl CodexService {
    /// Only native Windows uses the service's setup check.
    pub(crate) fn uses_windows_sandbox(&self) -> bool {
        self.dependencies().guest.is_none() && PathRules::NATIVE == PathRules::Windows
    }

    /// Ask the installation serving this account. Only an actual refusal disables the
    /// level. A timeout or failed read leaves Codex to enforce the sandbox on the turn.
    pub(crate) async fn sandbox_readiness(&self, account: &ProviderAccountId) -> SandboxReadiness {
        let result = if self.uses_windows_sandbox() {
            self.windows_sandbox_readiness().await
        } else {
            self.check_command_sandbox(account).await
        };
        match result {
            Ok(readiness) => readiness,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "could not read Codex sandbox readiness"
                );
                SandboxReadiness::Unread
            }
        }
    }

    async fn check_command_sandbox(
        &self,
        account: &ProviderAccountId,
    ) -> Result<SandboxReadiness, CodexError> {
        let dependencies = self.dependencies();
        let home = resolve_command_home(self, Some(account)).await?;
        let executable = home
            .executable(dependencies, dependencies.guest.as_ref())
            .await
            .map_err(CodexError::Driver)?;
        let mut arguments = home_exec_switches(&home.target.kind);
        arguments.extend(["sandbox", "--", "/bin/true"].map(str::to_owned));
        read_on_home(
            dependencies,
            &executable,
            &home,
            arguments,
            None,
            |result| match result {
                Ok(_) => Ok(SandboxReadiness::Ready),
                Err(CodexCommandError::Refused { words, exit }) => {
                    if matches!(*exit, CodexCommandError::Failed { .. }) && !words.trim().is_empty()
                    {
                        Ok(SandboxReadiness::refused(&words))
                    } else {
                        Ok(SandboxReadiness::Unread)
                    }
                }
                Err(error) => Err(CodexError::Transport {
                    detail: "Codex did not report sandbox readiness.".to_owned(),
                    cause: Some(Box::new(error)),
                }),
            },
        )
        .await
    }
}

/// A short command keeps its original directory identities and withdrawal authority
/// through executable resolution, including earlier commands on the same home.
pub(crate) struct CommandHome {
    /// The home supplying the command's configuration and sign-in.
    pub(crate) target: CodexServiceHome,
    /// The same check goes to each child, including a preliminary MCP listing.
    pub(crate) check: Option<ServiceLaunchCheck>,
    database: Option<ReadFolder>,
}

impl CodexServiceDependencies {
    /// A command independent of a running service belongs to its account's original lookup.
    pub(crate) fn admit_command(
        &self,
        account: &ProviderAccountId,
    ) -> Result<Arc<CancellationToken>, CodexError> {
        Ok(self.switching.admissions.begin(account)?.identity)
    }
}

impl CommandHome {
    /// Select a registered home for a command that has no running supervisor.
    pub(crate) fn selected(
        folders: ProviderAccountFolders,
        kind: CodexHomeKind,
        admission: Arc<CancellationToken>,
    ) -> Self {
        Self {
            target: CodexServiceHome {
                codex_home: folders.configuration_folder.clone(),
                kind,
            },
            check: Some(ServiceLaunchCheck {
                folders: LaunchFolders::registered(folders),
                withdrawing: admission.as_ref().clone(),
                admission: Some(admission),
            }),
            database: None,
        }
    }

    /// Keep the supervisor's original binding for commands that read its configuration.
    pub(crate) fn for_service(service: &CodexService) -> Result<Self, CodexError> {
        let mut check = service.launch_check();
        if let Some(account) = service.home().provider_account_id() {
            let check = check.as_mut().ok_or_else(changed_command_home)?;
            check.admission = Some(service.dependencies().admit_command(account)?);
        }
        if check.is_none()
            && !matches!(
                service.home().kind,
                CodexHomeKind::PersonalFolder | CodexHomeKind::Switching | CodexHomeKind::McpSignIn
            )
        {
            return Err(changed_command_home());
        }
        Ok(Self {
            target: service.home().clone(),
            check,
            database: None,
        })
    }

    /// Keep the original registration even when the service carries its payer in memory.
    pub(crate) async fn for_payer(
        service: &CodexService,
        account: Option<&ProviderAccountId>,
    ) -> Result<Self, CodexError> {
        if service.home().kind != CodexHomeKind::Switching {
            if let Some(owner) = service.home().provider_account_id()
                && account != Some(owner)
            {
                return Err(changed_command_home());
            }
            return Self::for_service(service);
        }
        let account = account.ok_or_else(changed_command_home)?;
        let dependencies = service.dependencies();
        let admission = dependencies.admit_command(account)?;
        let (folders, kind) =
            resolve_codex_account_folders(&dependencies.provider_accounts, account)
                .await
                .map_err(CodexError::Driver)?;
        let mut selected = Self::selected(folders, kind, admission);
        if let Some(check) = &mut selected.check {
            check.withdrawing = dependencies.switching.withdrawing.clone();
        }
        Ok(selected)
    }

    /// Carry the command's own working directory or local database to the dispatcher.
    pub(crate) fn use_folder(&mut self, folder: &ReadFolder) -> Result<(), CodexError> {
        let Some(ServiceLaunchCheck {
            folders: LaunchFolders::Account(_, selected),
            ..
        }) = &mut self.check
        else {
            return Err(changed_command_home());
        };
        if selected.is_some() {
            return Err(changed_command_home());
        }
        *selected = Some(folder.selection());
        Ok(())
    }

    /// Resolve only after selecting both the account and any guest-local database.
    pub(crate) async fn executable(
        &self,
        dependencies: &CodexServiceDependencies,
        guest: Option<&Arc<GuestHome>>,
    ) -> Result<ResolvedProviderExecutable, DriverError> {
        self.verify().await?;
        if let Some(guest) = guest
            && let Some(ServiceLaunchCheck {
                folders: LaunchFolders::Account(folders, Some(database)),
                ..
            }) = &self.check
        {
            let credentials = guest
                .mounted_path(&dependencies.data_folder, &folders.configuration_folder)
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
            return dependencies
                .guest_program(guest, credentials, Some(database.path().to_owned()))
                .resolve(&self.target)
                .await;
        }
        dependencies.program.resolve(&self.target).await
    }

    /// Refuse output from an account or temporary directory that changed during the read.
    pub(crate) async fn verify(&self) -> Result<(), DriverError> {
        if let Some(check) = &self.check {
            check
                .folders
                .verify()
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
            if check.is_withdrawn() {
                return Err(changed_command_home().into());
            }
        }
        Ok(())
    }
}

/// A switching service only carries a login in memory. Resolve the requested payer's
/// registered folders for the command. Other services keep their own original selection.
pub(crate) async fn resolve_command_home(
    service: &CodexService,
    provider_account_id: Option<&ProviderAccountId>,
) -> Result<CommandHome, CodexError> {
    let dependencies = service.dependencies();
    let mut home = CommandHome::for_payer(service, provider_account_id).await?;
    if let Some(guest) = &dependencies.guest
        && (matches!(home.target.kind, CodexHomeKind::Account(_))
            || service.home().kind == CodexHomeKind::Switching)
        && !service.uses_mounted_home()
    {
        let database = ReadFolder::create(
            &dependencies.data_folder,
            Some((guest, &dependencies.spawner)),
            &[crate::DESCRIPTOR.id, "catalog"],
        )
        .await
        .map_err(CodexError::Driver)?;
        home.use_folder(&database)?;
        home.database = Some(database);
    }
    Ok(home)
}

const HOME_UNAVAILABLE: &str = "The selected Codex account or folder is no longer available.";

/// Keep the sign-in failure that prevented the command from taking the home.
pub(crate) fn command_home_failure(error: DomainError) -> CodexError {
    CodexError::transport_failure(HOME_UNAVAILABLE, error)
}

/// An earlier selection or sign-in prevents use of the account's home.
pub(crate) fn changed_command_home() -> CodexError {
    CodexError::Transport {
        detail: HOME_UNAVAILABLE.to_owned(),
        cause: None,
    }
}

// Retain the receipt even if folder verification or temporary cleanup outlasts the deadline.
fn read_sign_out_exit(
    status: sidekicks_platforms::ChildExit,
    progress: &mut ProviderSignOutProgress,
) -> Result<(), CodexCommandError> {
    read_exit(status)?;
    progress.confirmed();
    Ok(())
}

fn read_exit(exit: sidekicks_platforms::ChildExit) -> Result<(), CodexCommandError> {
    if exit.exit_code == 0 && exit.signal_name.is_none() && exit.signal_number.is_none() {
        return Ok(());
    }
    Err(match exit.signal_name {
        Some(signal) => CodexCommandError::Signaled { signal },
        None => CodexCommandError::Failed {
            exit_code: exit.exit_code,
        },
    })
}
