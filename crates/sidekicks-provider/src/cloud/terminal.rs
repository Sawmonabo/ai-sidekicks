//! A provider command on the daemon's terminal. Dropping a pending request still
//! closes the terminal and its process tree.

use std::io;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::driver::child_records::SPAWN_NONCE_ENVIRONMENT_NAME;
use futures::future::BoxFuture;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::terminal::TerminalId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::PathRules;
use sidekicks_platforms::wsl::{Operation, WslStream};
use sidekicks_std::output_tail::OutputTail;
use sidekicks_terminal::raw::{KeepAllOutput, NoListener};
use sidekicks_terminal::{
    CommandLine, ScreenListener, ShellCommand, SpawnRequest, SpawnedTerminal, TerminalAnswers,
    TerminalClose, TerminalEvent, TerminalExit, TerminalHandle, TerminalOutput, Terminals,
};

use crate::account::read_folder::ReadFolderSelection;
use crate::driver::contract::error::DriverError;
use crate::process_registry::{ProviderProcessRegistry, TerminalWriter};
use crate::spawned_version::ResolvedProviderExecutable;
use crate::wsl::{GuestHome, GuestRoots, GuestTarget};

const ROWS: u16 = 40;
const COLUMNS: u16 = 240;

/// Opens a cloud command's terminal. Its arguments and environment travel on the private stream.
#[derive(serde::Serialize)]
pub struct OpenCloudTerminal;

impl Operation for OpenCloudTerminal {
    const SERVICE: &'static str = "cloud-terminal";
}

/// The daemon's terminals and the program that starts their shells.
#[derive(Clone)]
pub struct CloudTerminal {
    /// The shared process owner, also drained at daemon shutdown.
    pub terminals: Arc<Terminals>,
    /// The daemon's shell mode.
    pub shell_start: CommandLine,
}

/// The output and lifetime of a command running interactively.
pub struct CloudCommand {
    terminals: Arc<Terminals>,
    handle: Option<TerminalHandle>,
    output: TerminalOutput,
    tail: OutputTail<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
    /// The pid the provider's live session record belongs to.
    pub process_id: Option<u32>,
}

/// Whether a command can supply a result after the caller checks the provider's evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudCommandEnd {
    /// A clean exit or a confirmed shutdown initiated after receiving the result.
    Completed,
    /// An unsuccessful exit, signal or loss of the exit status.
    Failed,
}

impl CloudCommandEnd {
    fn from_exit(exit: TerminalExit) -> Self {
        if exit.exit_code == 0 && exit.signal_code.is_none() {
            Self::Completed
        } else {
            Self::Failed
        }
    }
}

/// A continuation resolved before the desktop process stops. The reservation
/// is taken only after its release and the final writer check.
pub struct PreparedConversation {
    /// The exact saved conversation in its original account home and place.
    pub reference: SessionId,
    /// The registry the driver consults on every competing write.
    pub processes: Arc<ProviderProcessRegistry>,
    /// The interactive program including its resume arguments.
    pub program: ProviderTerminal,
}

/// Transfer the reserved conversation to the lifetime of its interactive client.
pub type OpenConversation = Box<
    dyn FnOnce(ProviderTerminal, TerminalWriter) -> BoxFuture<'static, Result<(), HandlerError>>
        + Send,
>;

/// Return a refusal without passing the private command or its environment to the client.
pub fn handoff_refused() -> HandlerError {
    let message = "Check that the session is idle and its account is available.";
    DomainError::new(message, RefusalCode::SessionChangeRefused)
        .with_detail(serde_json::json!({"fallbackAction":message}))
        .into()
}

/// The driver's complete launch. Only the terminal owner can start it.
pub struct ProviderTerminal {
    command: ShellCommand,
    guest: Option<Arc<GuestHome>>,
    held: Option<ReadFolderSelection>,
    /// The program's initial display name.
    pub title: String,
}

impl ProviderTerminal {
    /// Use the driver's resolved arguments directly, never a shell command string.
    pub fn new(
        executable: ResolvedProviderExecutable,
        arguments: Vec<String>,
        folder: PathBuf,
        title: Option<&'static str>,
        held: Option<ReadFolderSelection>,
    ) -> Self {
        let command = ShellCommand {
            program: executable.start.program.to_string_lossy().into_owned(),
            arguments: executable
                .start
                .leading_arguments
                .into_iter()
                .map(|path| path.to_string_lossy().into_owned())
                .chain(arguments)
                .collect(),
            folder,
            environment: executable.environment,
            raw_command_tail: None,
        };

        Self {
            command,
            guest: executable.guest,
            held,
            title: title.map_or(executable.requested_command, str::to_owned),
        }
    }

    /// The terminal owner supplies its own color, accessibility and orphan settings.
    pub fn environment(&mut self) -> &mut Vec<(String, String)> {
        &mut self.command.environment
    }

    /// Confirm that the program belongs to the session's current place.
    pub fn distribution(&self) -> Option<&sidekicks_contracts::place::WslPlace> {
        self.guest.as_deref().map(|guest| &guest.place)
    }

    /// Starts the program and returns the process ID in its own execution place.
    /// Fails if the selected home, running distribution or terminal is unavailable.
    pub async fn spawn<L: ScreenListener>(
        self,
        owner: &CloudTerminal,
        tab: Option<TerminalId>,
        rows: u16,
        columns: u16,
        listen: impl FnOnce(TerminalAnswers) -> L,
    ) -> io::Result<(SpawnedTerminal<L>, Option<u32>)> {
        if let Some(guest) = self.guest {
            let (stream, process_id) = tokio::time::timeout(Duration::from_secs(15), async {
                let mut stream = GuestTarget::Selected(&guest)
                    .open(owner.terminals.spawner(), &OpenCloudTerminal)
                    .await?;
                stream
                    .reply(&(guest.roots(), self.command, rows, columns, tab))
                    .await?;
                let process_id: Option<u32> = stream.read_reply().await?;
                Ok::<_, io::Error>((stream, process_id))
            })
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
            let terminal = owner
                .terminals
                .attach(
                    stream,
                    PathRules::Posix,
                    rows,
                    columns,
                    listen,
                    KeepAllOutput,
                )
                .map_err(io::Error::other)?;
            Ok((terminal, process_id))
        } else {
            if let Some(held) = &self.held {
                held.verify().await?;
            }
            let terminal = owner.start(self.command, rows, columns, listen).await?;
            let process_id = terminal.process_id;
            Ok((terminal, process_id))
        }
    }
}

impl CloudTerminal {
    /// Runs a resolved command in the supplied folder, passing arguments directly. Fails when
    /// the terminal cannot start or is draining.
    pub async fn open(
        self,
        executable: ResolvedProviderExecutable,
        arguments: Vec<String>,
        folder: PathBuf,
    ) -> Result<CloudCommand, DriverError> {
        let (terminal, process_id) =
            ProviderTerminal::new(executable, arguments, folder, None, None)
                .spawn(&self, None, ROWS, COLUMNS, |_| NoListener)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
        Ok(CloudCommand {
            terminals: self.terminals,
            handle: Some(terminal.handle),
            output: terminal.output,
            tail: OutputTail::new(),
            process_id,
        })
    }

    async fn start<L: ScreenListener>(
        &self,
        command: ShellCommand,
        rows: u16,
        columns: u16,
        listen: impl FnOnce(TerminalAnswers) -> L,
    ) -> io::Result<SpawnedTerminal<L>> {
        self.terminals
            .spawn(
                SpawnRequest {
                    starts_with_agent: true,
                    working_directory: sidekicks_platforms::stable_working_folder(),
                    shell: command,
                    rows,
                    columns,
                    shell_start: self.shell_start.clone(),
                },
                listen,
                KeepAllOutput,
            )
            .await
            .map_err(io::Error::other)
    }

    /// Recheck the selected guest roots and start the guest PTY. A visible tab gets
    /// a guest nonce for the same folder-close bookkeeping as any interactive shell.
    /// Fails if the command, its home or its launch cannot be verified.
    pub async fn start_guest(
        &self,
        stream: &mut WslStream,
    ) -> io::Result<(SpawnedTerminal<NoListener>, Option<(TerminalId, String)>)> {
        let (roots, mut command, rows, columns, tab): (
            GuestRoots,
            ShellCommand,
            u16,
            u16,
            Option<TerminalId>,
        ) = stream.read_reply().await?;
        roots.checked(self.terminals.spawner()).await?;
        let registration = tab.map(|id| {
            let nonce = mint_uuid_v7().to_string();
            command
                .environment
                .push((SPAWN_NONCE_ENVIRONMENT_NAME.to_owned(), nonce.clone()));
            (id, nonce)
        });
        let terminal = self.start(command, rows, columns, |_| NoListener).await?;
        Ok((terminal, registration))
    }
}

impl CloudCommand {
    /// Accumulate the next output or report how the program ended after its last bytes.
    pub async fn next(&mut self) -> ControlFlow<CloudCommandEnd> {
        match self.output.next().await {
            Some(TerminalEvent::Output(bytes)) => {
                self.tail.push(&bytes);
                ControlFlow::Continue(())
            }
            Some(TerminalEvent::Exit(exit)) => ControlFlow::Break(CloudCommandEnd::from_exit(exit)),
            None => ControlFlow::Break(CloudCommandEnd::Failed),
        }
    }

    /// The output shown so far, for commands that stay attached after printing their answer.
    pub fn shown_text(&self) -> &str {
        self.tail.shown_text()
    }

    /// Close once and return the bounded text with the terminal's final outcome.
    /// An exit during a provider check can precede the caller's close.
    /// Fails when the process tree or its transport could not be closed.
    pub async fn finish(mut self) -> Result<(String, CloudCommandEnd), DriverError> {
        let handle = self
            .handle
            .take()
            .expect("the command still owns its terminal");
        let closed = self
            .terminals
            .close(handle)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let end = match closed {
            TerminalClose::Requested => CloudCommandEnd::Completed,
            TerminalClose::Exited(exit) => CloudCommandEnd::from_exit(exit),
            TerminalClose::Unconfirmed => CloudCommandEnd::Failed,
        };
        Ok((std::mem::take(&mut self.tail).into_text(), end))
    }
}

impl Drop for CloudCommand {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let terminals = Arc::clone(&self.terminals);
            tokio::spawn(async move {
                if let Err(error) = terminals.close(handle).await {
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "a canceled cloud command could not be closed"
                    );
                }
            });
        }
    }
}
