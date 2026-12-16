//! A short-lived provider command on the daemon's terminal. Dropping a pending request still
//! closes the terminal and its process tree.

use std::path::PathBuf;
use std::sync::Arc;

use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_std::output_tail::OutputTail;
use sidekicks_terminal::raw::{KeepAllOutput, NoListener};
use sidekicks_terminal::{
    CommandLine, ShellCommand, SpawnRequest, TerminalEvent, TerminalHandle, TerminalOutput,
    Terminals,
};

use crate::driver::contract::error::DriverError;
use crate::spawned_version::ResolvedProviderExecutable;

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
            folder: folder.clone(),
            environment: executable.environment,
            raw_command_tail: None,
        };
        let terminal = self
            .terminals
            .spawn(
                SpawnRequest {
                    shell: command.clone(),
                    fallback: command,
                    working_directory: folder,
                    rows: 40,
                    columns: 240,
                    shell_start: self.shell_start,
                },
                |_| NoListener,
                KeepAllOutput,
            )
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        Ok(CloudCommand {
            terminals: self.terminals,
            handle: Some(terminal.handle),
            output: terminal.output,
            tail: OutputTail::new(),
            process_id: terminal.process_id,
        })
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
