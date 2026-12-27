//! The authenticated channel's side of a relayed terminal command.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::PathBuf;
use std::process::{Command, ExitCode, ExitStatus};
use std::sync::{Arc, Mutex};

use sidekicks_platforms::{
    RelayedTerminalCommand, RelayedTerminalObserver, RelayedTerminalReading, RelayedTerminalStop,
    TerminalWrapperRestart, run_relayed_terminal,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::standard_error::write_error_line;

use super::{
    ARG0_FLAG, GoWait, INNER_FLAG, SharedRecords, WORDS_SEPARATOR, end_as_command_ended,
    exec_failed, exited_record, follow_stops, note, send_record, wait_for_go, word_command,
};
use crate::command::channel::PartyRecord;
use crate::command::channel::party::PartyRequests;

struct TerminalChannel {
    records: SharedRecords,
    requests: Mutex<Option<PartyRequests>>,
    command: Mutex<CommandStatus>,
}

#[derive(Default)]
struct CommandStatus {
    is_covered: bool,
    has_started: bool,
    exit: Option<ExitStatus>,
}

/// Runs the provider's relayed command under the platform terminal and reports its actual end.
pub(super) fn run_in_terminal(
    process_arguments: &[OsString],
    inner_program: fn() -> io::Result<PathBuf>,
    arg0: Option<&OsStr>,
    words: &[OsString],
    records: &SharedRecords,
    requests: Option<PartyRequests>,
) -> ExitCode {
    let command = word_command(None, words);
    let restart = Box::new(|| {
        let program = inner_program()?;
        let argument_zero = process_arguments.first().cloned().unwrap_or_default();
        let mut arguments = vec![INNER_FLAG.to_owned()];
        if let Some(arg0) = arg0 {
            arguments.extend([ARG0_FLAG.to_owned(), arg0.to_string_lossy().into_owned()]);
        }
        arguments.push(WORDS_SEPARATOR.to_owned());
        arguments.extend(words.iter().map(|word| word.to_string_lossy().into_owned()));
        Ok(TerminalWrapperRestart {
            program,
            argument_zero,
            arguments,
        })
    });
    run_observed(command, arg0, Some(restart), records, requests)
}

/// Waits until the service has set up the command's limit before releasing the launcher.
pub(super) fn run_observed(
    mut command: Command,
    argument_zero: Option<&OsStr>,
    restart: Option<Box<dyn FnOnce() -> io::Result<TerminalWrapperRestart> + '_>>,
    records: &SharedRecords,
    mut requests: Option<PartyRequests>,
) -> ExitCode {
    let mut status = CommandStatus::default();
    let mut memory_group = None;
    if let Some(requests) = &mut requests {
        match wait_for_go(requests, records, false) {
            GoWait::Go {
                is_covered,
                memory_group: group,
                owner,
            } => {
                super::apply_agent_hook(&mut command, owner);
                status.is_covered = is_covered;
                memory_group = group;
            }
            GoWait::Stopped => {
                send_record(records, &PartyRecord::Stopped {});
                return ExitCode::FAILURE;
            }
        }
    }
    let channel = Arc::new(TerminalChannel {
        records: Arc::clone(records),
        requests: Mutex::new(requests),
        command: Mutex::new(status),
    });
    let observer: Arc<dyn RelayedTerminalObserver> = channel.clone();
    let request = RelayedTerminalCommand {
        command: &command,
        argument_zero,
        memory_group,
        restart,
    };
    match run_relayed_terminal(request, &observer) {
        Ok(status) => end_as_command_ended(status),
        Err(error) => {
            let command = lock(&channel.command);
            if !command.has_started {
                return exec_failed(&error);
            }
            write_error_line(&format!(
                "sidekicks-command-wrapper lost its command: {error}"
            ));
            command.exit.map_or(ExitCode::FAILURE, end_as_command_ended)
        }
    }
}

impl RelayedTerminalObserver for TerminalChannel {
    fn started(&self) {
        let mut command = lock(&self.command);
        command.has_started = true;
        send_record(
            &self.records,
            &PartyRecord::Began {
                is_covered: command.is_covered,
            },
        );
    }

    fn exited(&self, status: ExitStatus) {
        lock(&self.command).exit = Some(status);
        send_record(&self.records, &exited_record(status));
    }

    fn observes_input(&self) -> bool {
        lock(&self.records).is_some()
    }

    fn input_read(&self, reading: RelayedTerminalReading) {
        let record = match reading {
            RelayedTerminalReading::Terminal {
                terminal,
                output_tail,
            } => PartyRecord::Terminal {
                device: terminal.device,
                master: terminal.master,
                output_tail,
            },
            RelayedTerminalReading::InputWait(input) => PartyRecord::InputWait {
                is_waiting: input.is_waiting,
                should_mask_input: input.should_mask_input,
            },
        };
        send_record(&self.records, &record);
    }

    fn follow_stops(&self, stop: RelayedTerminalStop) {
        if let Some(requests) = lock(&self.requests).take() {
            let records = Arc::clone(&self.records);
            follow_stops(requests, Arc::clone(&records), false, move || {
                stop(&|| send_record(&records, &PartyRecord::Stopped {}))
            });
        }
    }

    fn warn(&self, message: &str) {
        note(&self.records, message);
    }
}
