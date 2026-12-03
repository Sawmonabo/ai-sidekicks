//! The authenticated channel's side of a relayed terminal command.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::PathBuf;
use std::process::{ExitCode, ExitStatus};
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
    coverage: Option<bool>,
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
    let channel = Arc::new(TerminalChannel {
        records: Arc::clone(records),
        requests: Mutex::new(requests),
        command: Mutex::new(CommandStatus::default()),
    });
    let command = word_command(None, words);
    let request = RelayedTerminalCommand {
        command: &command,
        argument_zero: arg0,
        restart: Box::new(|| {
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
        }),
    };
    let observer: Arc<dyn RelayedTerminalObserver> = channel.clone();
    match run_relayed_terminal(request, &observer) {
        Ok(Some(status)) => end_as_command_ended(status),
        Ok(None) => ExitCode::FAILURE,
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
    fn can_start(&self) -> bool {
        let mut requests = lock(&self.requests);
        match requests
            .as_mut()
            .map_or(GoWait::Go { is_covered: false }, |requests| {
                wait_for_go(requests, &self.records)
            }) {
            GoWait::Go { is_covered } => {
                lock(&self.command).coverage = Some(is_covered);
                true
            }
            GoWait::Stopped => {
                send_record(&self.records, &PartyRecord::Stopped {});
                false
            }
        }
    }

    fn started(&self) {
        let mut command = lock(&self.command);
        command.has_started = true;
        if let Some(is_covered) = command.coverage {
            send_record(&self.records, &PartyRecord::Began { is_covered });
        }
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
            follow_stops(requests, Arc::clone(&records), move || {
                stop(&|| send_record(&records, &PartyRecord::Stopped {}))
            });
        }
    }

    fn warn(&self, message: &str) {
        note(&self.records, message);
    }
}
