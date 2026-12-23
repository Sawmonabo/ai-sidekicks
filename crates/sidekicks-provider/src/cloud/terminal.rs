//! A short-lived provider command on the daemon's terminal. Dropping a pending request still
//! closes the terminal and its process tree.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_platforms::PathRules;
use sidekicks_platforms::wsl::{self, Operation, WslStream};
use sidekicks_std::output_tail::OutputTail;
use sidekicks_terminal::raw::{KeepAllOutput, NoListener};
use sidekicks_terminal::{
    CommandLine, ShellCommand, SpawnRequest, SpawnedTerminal, TerminalEvent, TerminalHandle,
    TerminalOutput, Terminals,
};

use crate::driver::contract::error::DriverError;
use crate::spawned_version::ResolvedProviderExecutable;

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

impl CloudTerminal {
    /// Runs a resolved command in the supplied folder, passing arguments directly. Fails when
    /// the terminal cannot start or is draining.
    pub async fn open(
        self,
        executable: ResolvedProviderExecutable,
        arguments: Vec<String>,
        folder: PathBuf,
    ) -> Result<CloudCommand, DriverError> {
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
        let internal = |error: io::Error| DriverError::Internal(Box::new(error));
        let (terminal, process_id) = if let Some(guest) = executable.guest {
            let mut stream = wsl::open(self.terminals.spawner(), &guest.place, &OpenCloudTerminal)
                .await
                .map_err(internal)?;
            stream.reply(&command).await.map_err(internal)?;
            let process_id = stream.read_reply().await.map_err(internal)?;
            let terminal = self
                .terminals
                .attach(
                    stream,
                    PathRules::Posix,
                    ROWS,
                    COLUMNS,
                    |_| NoListener,
                    KeepAllOutput,
                )
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
            (terminal, process_id)
        } else {
            let terminal = self.start(command).await.map_err(internal)?;
            let process_id = terminal.process_id;
            (terminal, process_id)
        };
        Ok(CloudCommand {
            terminals: self.terminals,
            handle: Some(terminal.handle),
            output: terminal.output,
            tail: OutputTail::new(),
            process_id,
        })
    }

    async fn start(&self, command: ShellCommand) -> io::Result<SpawnedTerminal<NoListener>> {
        self.terminals
            .spawn(
                SpawnRequest {
                    working_directory: sidekicks_platforms::stable_working_folder(),
                    shell: command,
                    rows: ROWS,
                    columns: COLUMNS,
                    shell_start: self.shell_start.clone(),
                },
                |_| NoListener,
                KeepAllOutput,
            )
            .await
            .map_err(io::Error::other)
    }

    /// Owns the PTY in the distribution until the daemon closes it or the stream disappears.
    pub async fn serve(&self, mut stream: WslStream) -> io::Result<()> {
        let terminal = self.start(stream.read_reply().await?).await?;
        if let Err(error) = stream.reply(&terminal.process_id).await {
            self.terminals
                .close(terminal.handle)
                .await
                .map_err(io::Error::other)?;
            return Err(error);
        }
        sidekicks_terminal::wsl::serve(&self.terminals, terminal, stream).await
    }
}

impl CloudCommand {
    /// Waits for more terminal output. False means the command ended.
    pub async fn next(&mut self) -> bool {
        if let Some(TerminalEvent::Output(bytes)) = self.output.next().await {
            self.tail.push(&bytes);
            true
        } else {
            false
        }
    }

    /// The output shown so far, for commands that stay attached after printing their answer.
    pub fn shown_text(&self) -> &str {
        self.tail.shown_text()
    }

    /// Ends the whole command and returns the bounded output with terminal escapes interpreted.
    pub async fn finish(mut self) -> Result<String, DriverError> {
        if let Some(handle) = self.handle.take() {
            self.terminals
                .close(handle)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
        }
        Ok(std::mem::take(&mut self.tail).into_text())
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
