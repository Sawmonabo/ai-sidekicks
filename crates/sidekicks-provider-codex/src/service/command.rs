//! A short Codex command the daemon runs to its end, for what it prints or for its exit and, when
//! it fails, Codex's words for why.

use std::borrow::Cow;
use std::io;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_platforms::{
    ChildTree, ChildTreeOutputError, Spawner, read_bounded_to_end, read_child_exit,
    read_stderr_left_at_exit, start_child_tree,
};
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_provider::wsl::{self, GuestHome, GuestLaunch};
use sidekicks_std::output_tail::{NO_OUTPUT, OutputTail, read_output_chunks};
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;

use crate::service::home::{CodexHomeKind, CodexServiceHome, resolve_codex_account_home};
use crate::service::process::CodexProcessLaunch;
use crate::service::registry::home_exec_switches;
use crate::service::supervisor::start::compose_codex_native_launch;
use crate::service::supervisor::{CodexService, CodexServiceDependencies};
use crate::session::errors::CodexError;

/// The most a short command may print; the catalog dump, the largest, measured near 660 KB.
const CODEX_COMMAND_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// How long `codex debug models` may run: Codex bounds its models fetch at 5 s, and the command's
/// own start measured at most 119.5 ms over 20 signed-out runs.
const CODEX_CATALOG_READ_DEADLINE: Duration = Duration::from_millis(5_120);

/// How long a short command stopped past its deadline or its cap has to end before its tree is
/// killed: it holds nothing to save, so the wait only lets it end what it started.
const CODEX_COMMAND_STOP_GRACE: Duration = Duration::from_millis(500);

/// Whose model catalog a dump is: the account the service runs on, else the home it ran on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CodexCatalogOwner {
    /// The account whose sign-in the dump ran under.
    Account(ProviderAccountId, Option<WslPlace>),
    /// A home that runs on no account, the person's own Codex folder among them.
    Home(PathBuf),
}

impl CodexCatalogOwner {
    /// Whose catalog `service` reads now: the account it runs on, else its home.
    pub(crate) fn of(service: &CodexService) -> Self {
        service.provider_account_id().map_or_else(
            || Self::Home(service.home().codex_home.clone()),
            |id| {
                Self::Account(
                    id,
                    service
                        .dependencies()
                        .guest
                        .as_ref()
                        .map(|guest| guest.place.clone()),
                )
            },
        )
    }

    /// Whether a removed account owns this reading, in any place.
    pub(crate) fn belongs_to(&self, account: &ProviderAccountId) -> bool {
        matches!(self,Self::Account(owner,_) if owner==account)
    }
}

/// One `codex debug models` dump and whose catalog it is.
pub(crate) struct CodexCatalogDump {
    /// Whose catalog the dump is.
    pub(crate) owner: CodexCatalogOwner,
    /// The dump, as Codex printed it.
    pub(crate) text: String,
}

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
        /// The timer's end.
        #[source]
        elapsed: tokio::time::error::Elapsed,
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
/// answers its standard output; its input is optional and a failure carries its error tail. Fails with
/// [`CodexCommandError`] when it cannot start, prints past 16 MiB, outlives `deadline` (either of
/// which stops its whole tree, within [`CODEX_COMMAND_STOP_GRACE`] more), exits with a failure
/// code or a signal, or prints anything but UTF-8 text.
pub(crate) async fn run_codex_command(
    spawner: &Spawner,
    launch: CodexProcessLaunch,
    deadline: Duration,
    input: Option<Vec<u8>>,
) -> Result<String, CodexCommandError> {
    let events = launch.arguments.iter().any(|word| word == "exec")
        && launch.arguments.iter().any(|word| word == "--json");
    if let Some(guest) = launch.distribution.clone() {
        return tokio::time::timeout(
            deadline,
            read_distribution_command(spawner, &guest, launch, input, events),
        )
        .await
        .map_err(|elapsed| CodexCommandError::DeadlinePassed { deadline, elapsed })?;
    }
    let mut command = launch.into_command();
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = start_codex_child_tree(spawner, command)
        .await
        .map_err(CodexCommandError::Start)?;
    let ran = tokio::time::timeout(
        deadline,
        child.wait_with_output(input, CODEX_COMMAND_MAX_OUTPUT_BYTES),
    )
    .await;
    let failure = match ran {
        Ok(Ok(output)) => {
            return command_result(
                read_child_exit(&output.status, None),
                output.stdout,
                &output.stderr,
                events,
            );
        }
        Ok(Err(error)) => error.into(),
        Err(elapsed) => CodexCommandError::DeadlinePassed { deadline, elapsed },
    };
    stop_codex_child_tree(&mut child, CODEX_COMMAND_STOP_GRACE)
        .await
        .map_err(CodexCommandError::End)?;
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
    let mut child = wsl::launch(
        spawner,
        GuestLaunch::Provider(guest),
        launch.into_guest(),
        None,
    )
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

/// Starts a short Codex command on `spawner`'s thread and waits for its own exit, ending its tree
/// if the caller drops the wait. A failed start, wait or exit returns [`CodexCommandError`], with
/// Codex's words from its error output when available.
pub(crate) async fn run_codex_command_to_exit(
    spawner: &Spawner,
    launch: CodexProcessLaunch,
) -> Result<(), CodexCommandError> {
    if let Some(guest) = launch.distribution.clone() {
        let mut child = wsl::launch(
            spawner,
            GuestLaunch::Provider(&guest),
            launch.into_guest(),
            None,
        )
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
        return read_exit(status).map_err(|exit| with_error_output(exit, tail));
    }
    let mut command = launch.into_command();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = start_codex_child_tree(spawner, command)
        .await
        .map_err(CodexCommandError::Start)?;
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
    read_command_exit(status).map_err(|exit| with_error_output(exit, tail))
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

/// The model catalog `service`'s account sees, as `codex debug models` prints it, run by the
/// Codex command resolved now for the home [`resolve_command_home`] gives, with that home's own
/// switches. Fails as that resolve fails, with the resolve's driver error, as the launch's
/// composition fails, and with `CodexError::Transport` carrying the command's failure.
pub(crate) async fn read_codex_model_catalog_dump(
    service: &CodexService,
) -> Result<CodexCatalogDump, CodexError> {
    let dependencies = service.dependencies();
    let owner = CodexCatalogOwner::of(service);
    let provider_account_id = match &owner {
        CodexCatalogOwner::Account(provider_account_id, _) => Some(provider_account_id),
        CodexCatalogOwner::Home(_) => None,
    };
    // A catalog miss may renew the account. The Linux command uses its only credential
    // store through the mount, under the same hold as a refresh, and runs no turn.
    let mounted = dependencies.guest.as_deref().zip(provider_account_id);
    let _hold = if let Some((_, account)) = mounted {
        let homes = dependencies
            .account_home_lock
            .require_port()
            .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
        Some(homes.hold_after_sign_in(account).await)
    } else {
        None
    };
    let home = if let Some((_, account)) = mounted {
        Cow::Owned(
            resolve_codex_account_home(&dependencies.provider_accounts, account)
                .await
                .map_err(CodexError::Driver)?,
        )
    } else {
        resolve_command_home(service, provider_account_id).await?
    };
    let executable = dependencies
        .program
        .resolve(&home)
        .await
        .map_err(CodexError::Driver)?;
    let text = read_home_model_catalog(dependencies, &executable, &home).await?;
    Ok(CodexCatalogDump { owner, text })
}

/// Runs the model dump in the given home. A mounted credential home needs its own guest database.
pub(crate) async fn read_home_model_catalog(
    dependencies: &CodexServiceDependencies,
    executable: &ResolvedProviderExecutable,
    home: &CodexServiceHome,
) -> Result<String, CodexError> {
    let mut arguments = home_exec_switches(&home.kind);
    arguments.extend(["debug".to_owned(), "models".to_owned()]);
    let mut launch = compose_codex_native_launch(&dependencies.data_folder, executable, arguments)
        .await?
        .launch;
    let database = if let Some(guest) = dependencies.guest.as_deref()
        && matches!(home.kind, CodexHomeKind::Account(_))
    {
        let credentials = guest
            .mounted_path(&dependencies.data_folder, &home.codex_home)
            .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
        let folder = ReadFolder::create(
            &dependencies.data_folder,
            Some(guest),
            &[crate::DESCRIPTOR.id, "catalog"],
        )
        .await
        .map_err(CodexError::Driver)?;
        launch
            .environment
            .retain(|(name, _)| name != "CODEX_HOME" && name != "CODEX_SQLITE_HOME");
        launch.environment.extend([
            (
                "CODEX_HOME".to_owned(),
                credentials.to_string_lossy().into_owned(),
            ),
            (
                "CODEX_SQLITE_HOME".to_owned(),
                folder.path().to_string_lossy().into_owned(),
            ),
        ]);
        Some(folder)
    } else {
        None
    };
    let result = run_codex_command(
        &dependencies.spawner,
        launch,
        CODEX_CATALOG_READ_DEADLINE,
        None,
    )
    .await;
    if let Some(database) = database {
        database.remove().await;
    }
    result.map_err(|error| CodexError::Transport {
        detail: "Codex's model catalog could not be read.".to_owned(),
        cause: Some(Box::new(error)),
    })
}

/// The home a short Codex command for `service` runs on to sign in as `provider_account_id`: on
/// the switching home, which keeps the sign-in it carries in its memory alone, that account's own
/// home; else `service`'s home. Fails with `CodexError::Transport` on the switching home with no
/// account, and with the driver error of the account's home's resolve.
pub(crate) async fn resolve_command_home<'service>(
    service: &'service CodexService,
    provider_account_id: Option<&ProviderAccountId>,
) -> Result<Cow<'service, CodexServiceHome>, CodexError> {
    match &service.home().kind {
        CodexHomeKind::Switching => {
            let Some(provider_account_id) = provider_account_id else {
                return Err(CodexError::Transport {
                    detail: "The switching Codex service carries no account, so a Codex command \
                             cannot sign in on it."
                        .to_owned(),
                    cause: None,
                });
            };
            resolve_codex_account_home(
                &service.dependencies().provider_accounts,
                provider_account_id,
            )
            .await
            .map(Cow::Owned)
            .map_err(CodexError::Driver)
        }
        CodexHomeKind::Account(_)
        | CodexHomeKind::ApiKeyAccount(_)
        | CodexHomeKind::PersonalFolder
        | CodexHomeKind::CapabilityRead
        | CodexHomeKind::McpSignIn
        | CodexHomeKind::RemovedAccount
        | CodexHomeKind::TokenStatusRead => Ok(Cow::Borrowed(service.home())),
    }
}

/// Starts `command` on `spawner`'s thread leading a tree of its own, so its stop, and its drop
/// before it is reaped, reach everything it started. Fails with the spawn's error.
pub(crate) async fn start_codex_child_tree(
    spawner: &Spawner,
    command: Command,
) -> io::Result<ChildTree> {
    let daemon_pid = std::process::id();
    spawner
        .run(move || start_child_tree(command, daemon_pid))
        .await
        .and_then(|spawned| spawned)
}

/// Asks `child` and everything it started to stop, waits up to `grace` for the child's exit, then
/// kills what is left of its tree and reaps the child. Fails with the ask's, the wait's or the
/// end's error; the tree is ended whatever the ask or the wait did.
pub(crate) async fn stop_codex_child_tree(
    child: &mut ChildTree,
    grace: Duration,
) -> io::Result<()> {
    let asked = child.ask_tree_to_stop().await;
    let waited = match asked {
        Ok(()) => tokio::time::timeout(grace, child.wait_for_exit())
            .await
            .unwrap_or(Ok(())),
        Err(error) => Err(error),
    };
    let ended = child.end_tree().await;
    waited.and(ended)
}

// A clean exit, or the code or signal that ended the command.
fn read_command_exit(status: ExitStatus) -> Result<(), CodexCommandError> {
    read_exit(read_child_exit(&status, None))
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
