//! The `sidekicks-command-wrapper` mode a provider runs every shell command through. A line that is
//! no agent's command (a hook, a status line, a tool server's start) is run at once by the POSIX
//! shell, `sh -c <line>`, except for protected entries that require a sealed decision.
//! An agent's command is told to the daemon over the
//! conversation's channel, started in a process group of its own (an agent's line by the shell the
//! provider wrote it for), its stop signals passed on to that group and its end told and taken as
//! the wrapper's own; one the provider starts with a terminal runs in a terminal the wrapper opens,
//! whose master the wrapper holds, so it copies bytes both ways and reports what the master shows.
//! The wrapper runs no runtime and keeps no log: blocking reads and writes, one signal thread and a
//! thread per copy; what it could not do goes to the daemon as a record, and on standard error
//! where it changes how the command runs.

use std::env::consts::EXE_SUFFIX;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use sidekicks_platforms::sandbox_programs::wait_for_prefix;
use sidekicks_platforms::{
    POSIX_SHELL, PathRules, PinnedProcess, TerminalSignal, USES_COMMAND_GROUPS, end_as_child_ended,
    end_by_stop_signal, exec_command, handle_wrapper_signals, name_program, read_child_exit,
    read_descriptor_path, reap_taken_in_orphans_except, run_foreground_job, signal_command_group,
    start_in_own_group, stop_signal_number, take_in_orphans, wait_for_exit,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::standard_error::write_error_line;
use sidekicks_workspace::git::process::attribution::{CommandOwner, command_environment};

use self::terminal::{run_in_terminal, run_observed};
use crate::command::channel::party::{
    PartyLaunch, PartyRecords, PartyRequests, PartyStart, RequestError, own_arguments,
};
use crate::command::channel::{
    ACKNOWLEDGMENT_WAIT, DaemonRequest, PARTY_SECRET_VARIABLE, PartyRecord,
};
use crate::driver::ProviderDescriptorLookup;

mod prefix;
mod terminal;

pub use prefix::run_protected_target;

/// The name of the link a provider runs every shell command through, which reaches this mode.
pub const COMMAND_WRAPPER_PROGRAM_NAME: &str = "sidekicks-command-wrapper";

/// The variable naming the provider whose shell prefix the wrapper serves, so it reads that
/// provider's line shape.
pub const COMMAND_PROVIDER_VARIABLE: &str = "SIDEKICKS_COMMAND_PROVIDER";

/// The flags the relay writes ahead of a relayed command's own words, and the inner mode's flag.
const CONVERSATION_FLAG: &str = "--conversation";
const PROCESS_FLAG: &str = "--process";
const ARG0_FLAG: &str = "--arg0";
const TTY_FLAG: &str = "--tty";
const INNER_FLAG: &str = "--inner";
const WORDS_SEPARATOR: &str = "--";

/// The party's records, shared by the threads that write them; `None` where the command runs
/// uncovered.
type SharedRecords = Arc<Mutex<Option<PartyRecords>>>;

/// The forms the wrapper is started in.
#[derive(Debug, PartialEq, Eq)]
enum WrapperForm {
    /// A provider's shell prefix: one line, which a shell runs.
    Line(OsString),
    /// The relay's rewrite of a command's start: the command's own words, the name it runs under,
    /// the provider's handle on its process and whether it runs in a terminal.
    Relayed {
        process: String,
        arg0: Option<OsString>,
        is_tty: bool,
        words: Vec<OsString>,
    },
    /// The wrapper started again inside the command's terminal, the session's leader, which runs
    /// the words as the terminal's foreground job and ends as they ended.
    Inner {
        arg0: Option<OsString>,
        words: Vec<OsString>,
    },
}

/// Where the wrapper's command is, which the signal thread, the daemon's stop and the wait read
/// under one lock, so a stop or a signal never reaches a reaped command's reused id and `Stopped`
/// is sent before `Exited`.
enum CommandState {
    /// Not started yet: a stop signal ends the wrapper as that signal would.
    NotStarted,
    /// Running, leading the process group `group`.
    Running { group: u32 },
    /// Reaped.
    Reaped,
}

type SharedState = Arc<Mutex<CommandState>>;

/// How the wrapper's wait for the daemon's `go` ended.
enum GoWait {
    /// The command runs: covered where the daemon answered `go`.
    Go {
        is_covered: bool,
        memory_group: Option<String>,
        owner: Option<CommandOwner>,
    },
    /// The daemon's stop came first, so the command never runs.
    Stopped,
}

/// The command wrapper's link in `program_link_folder`, the folder of the daemon's mode links.
pub fn command_wrapper_program_path(program_link_folder: &Path) -> PathBuf {
    program_link_folder.join(format!("{COMMAND_WRAPPER_PROGRAM_NAME}{EXE_SUFFIX}"))
}

/// Runs the wrapper with this process's own arguments, reading a line's provider through
/// `find_descriptor`, answering the exit code its command ended with.
pub fn run_command_wrapper(find_descriptor: &ProviderDescriptorLookup) -> ExitCode {
    let process_arguments: Vec<OsString> = std::env::args_os().collect();
    run_command_wrapper_with(
        &process_arguments,
        own_arguments(&process_arguments),
        std::env::current_exe,
        find_descriptor,
    )
}

/// Runs the wrapper over `own_arguments`, the arguments its form is read from, restarting through
/// `process_arguments`, all of this process's own, and through the program `inner_program` reads
/// for the inner form in a command's terminal, a line's provider and its shell prefix contract
/// found through `find_descriptor`; answers the exit code the command ended with, `64` for
/// arguments of no form and `126` for a command that could not start.
pub(crate) fn run_command_wrapper_with(
    process_arguments: &[OsString],
    own_arguments: &[OsString],
    inner_program: fn() -> io::Result<PathBuf>,
    find_descriptor: &ProviderDescriptorLookup,
) -> ExitCode {
    let launch = match PartyLaunch::read(process_arguments) {
        Ok(launch) => launch,
        Err(error) => return exec_failed(&error),
    };
    if let Some(id) = own_arguments
        .first()
        .and_then(|arg| arg.to_str())
        .and_then(|arg| arg.strip_prefix(crate::command::channel::prefix::PROTECTED_PREFIX))
    {
        if own_arguments.len() != 1 {
            return ExitCode::from(126);
        }
        return prefix::run(launch, id, find_descriptor);
    }
    let Some(form) = read_form(own_arguments) else {
        write_error_line(
            "sidekicks-command-wrapper takes one line, or the relay's flags and words",
        );
        return ExitCode::from(64);
    };
    match form {
        WrapperForm::Line(line) => {
            let agent_command = std::env::var(COMMAND_PROVIDER_VARIABLE)
                .ok()
                .and_then(|provider| find_descriptor(&provider))
                .and_then(|descriptor| descriptor.shell_prefix_command.as_ref())
                .zip(line.to_str())
                .and_then(|(prefix, line)| {
                    (prefix.read_agent_command)(line)
                        .map(|command| (prefix.shell_variable, command))
                });
            match agent_command {
                None => exec_failed(&exec_command(&mut shell_line(
                    Path::new(POSIX_SHELL),
                    &line,
                ))),
                Some((shell_variable, command)) => {
                    let shell = named_shell(shell_variable);
                    run_line_command(launch, &shell, &line, command)
                }
            }
        }
        WrapperForm::Relayed {
            process,
            arg0,
            is_tty,
            words,
        } => run_relayed_command(
            launch,
            inner_program,
            &process,
            arg0.as_deref(),
            is_tty,
            &words,
        ),
        WrapperForm::Inner { arg0, words } => {
            match run_foreground_job(&mut word_command(arg0.as_deref(), &words)) {
                Ok(status) => end_as_command_ended(status),
                Err(error) => exec_failed(&error),
            }
        }
    }
}

/// Runs a provider's line for an agent's `command` with `shell`: its signals passed on from the
/// start, told to the daemon, started once the daemon answers `go`, or uncovered where no
/// acknowledgment comes within [`ACKNOWLEDGMENT_WAIT`]. A stop before `go` ends the wrapper
/// unrun. Once the command runs a stop kills its process group.
fn run_line_command(
    launch: PartyLaunch<'_>,
    shell: &Path,
    line: &OsStr,
    command: String,
) -> ExitCode {
    let (records, requests) = join_channel(launch, false);
    run_line(shell_line(shell, line), command, records, requests, false)
}

fn run_line(
    program: Command,
    command: String,
    records: SharedRecords,
    requests: Option<PartyRequests>,
    required: bool,
) -> ExitCode {
    let state = command_group(&records, false);
    let stdout_path = read_descriptor_path(io::stdout()).ok();
    send_record(
        &records,
        &PartyRecord::Starting {
            command,
            stdout_path,
            process: None,
        },
    );
    run_piped(program, None, state.as_ref(), &records, requests, required)
}

fn command_group(records: &SharedRecords, server: bool) -> Option<SharedState> {
    if !USES_COMMAND_GROUPS {
        return None;
    }
    let state = Arc::new(Mutex::new(CommandState::NotStarted));
    if let Err(error) = pass_signals_to_group(&state, records, server) {
        if server {
            return None;
        }
        write_error_line(&format!(
            "sidekicks-command-wrapper cannot pass its signals on: {error}"
        ));
    }
    Some(state)
}

// A relayed command already carries its own run. Only uniquely paired lines receive a
// run from the channel. The shell inherits these settings for this command tree alone.
fn apply_agent_hook(command: &mut Command, owner: Option<CommandOwner>) {
    if let Some(owner) = owner
        && let Some(wrapper) = std::env::args_os().next()
    {
        let additions = command_environment(
            owner,
            Path::new(&wrapper),
            PathRules::NATIVE,
            |name| match command.get_envs().find(|(key, _)| *key == name) {
                Some((_, value)) => value?.to_str().map(str::to_owned),
                None => std::env::var(name).ok(),
            },
        );
        command.envs(additions);
    }
}

fn run_piped(
    mut command: Command,
    arg0: Option<&OsStr>,
    state: Option<&SharedState>,
    records: &SharedRecords,
    mut requests: Option<PartyRequests>,
    required: bool,
) -> ExitCode {
    let Some(state) = state else {
        return run_observed(command, arg0, None, records, requests);
    };
    if let Some(requests) = requests.as_mut() {
        match wait_for_go(requests, records, required) {
            GoWait::Go {
                is_covered, owner, ..
            } => {
                apply_agent_hook(&mut command, owner);
                send_record(records, &PartyRecord::Began { is_covered });
            }
            GoWait::Stopped => {
                // A signal's exit must not follow the stop.
                let _state = lock(state);
                send_record(records, &PartyRecord::Stopped {});
                return end_as_stopped();
            }
        }
    }
    run_child(command, state, records, requests, None)
}

/// Reports a relayed command by its process handle, then runs it in the requested terminal or
/// directly as the wrapper's child.
fn run_relayed_command(
    launch: PartyLaunch<'_>,
    inner_program: fn() -> io::Result<PathBuf>,
    process: &str,
    arg0: Option<&OsStr>,
    is_tty: bool,
    words: &[OsString],
) -> ExitCode {
    let process_arguments = launch.arguments;
    let (records, requests) = join_channel(launch, is_tty);
    let state = if is_tty {
        None
    } else {
        command_group(&records, false)
    };
    send_record(
        &records,
        &PartyRecord::Starting {
            command: words
                .iter()
                .map(|word| word.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" "),
            stdout_path: None,
            process: Some(process.to_owned()),
        },
    );
    if is_tty {
        run_in_terminal(
            process_arguments,
            inner_program,
            arg0,
            words,
            &records,
            requests,
        )
    } else {
        run_piped(
            word_command(arg0, words),
            arg0,
            state.as_ref(),
            &records,
            requests,
            false,
        )
    }
}

/// Reads the wrapper's form from its own arguments; `None` for any other arguments.
fn read_form(arguments: &[OsString]) -> Option<WrapperForm> {
    let first = arguments.first()?;
    if first == CONVERSATION_FLAG || first == INNER_FLAG {
        let is_inner = first == INNER_FLAG;
        let mut process = None;
        let mut arg0 = None;
        let mut is_tty = false;
        let mut rest = arguments.iter().skip(1);
        if !is_inner {
            // The conversation's folder, which the relay names for a reader of the arguments.
            rest.next()?;
        }
        loop {
            let flag = rest.next()?;
            if flag == WORDS_SEPARATOR {
                break;
            }
            if flag == ARG0_FLAG {
                arg0 = Some(rest.next()?.clone());
            } else if flag == TTY_FLAG && !is_inner {
                is_tty = true;
            } else if flag == PROCESS_FLAG && !is_inner {
                process = Some(rest.next()?.to_str()?.to_owned());
            } else {
                return None;
            }
        }
        let words: Vec<OsString> = rest.cloned().collect();
        words.first()?;
        return Some(if is_inner {
            WrapperForm::Inner { arg0, words }
        } else {
            WrapperForm::Relayed {
                process: process?,
                arg0,
                is_tty,
                words,
            }
        });
    }
    match arguments {
        [line] => Some(WrapperForm::Line(line.clone())),
        _ => None,
    }
}

/// The shell `variable` names by its absolute path, which the provider wrote an agent's line for;
/// the POSIX shell, said on standard error, where it names none.
fn named_shell(variable: &str) -> PathBuf {
    match std::env::var_os(variable).map(PathBuf::from) {
        Some(shell) if shell.is_absolute() && shell.is_file() => shell,
        named => {
            let named =
                named.map_or_else(|| "nothing".to_owned(), |named| named.display().to_string());
            write_error_line(&format!(
                "sidekicks-command-wrapper runs the command with {POSIX_SHELL}, \
                 since {variable} names {named}, no shell's absolute path"
            ));
            PathBuf::from(POSIX_SHELL)
        }
    }
}

/// `<shell> -c <line>`, run under the shell's file name, without the party's secret variable.
fn shell_line(shell: &Path, line: &OsStr) -> Command {
    let mut command = Command::new(shell);
    if USES_COMMAND_GROUPS
        && let Some(name) = shell.file_name()
        && let Err(error) = name_program(&mut command, name)
    {
        write_error_line(&format!(
            "sidekicks-command-wrapper could not name the shell: {error}"
        ));
    }
    command.arg("-c").arg(line);
    without_party_secret(command)
}

/// The command `words` name, run under `arg0` where it is given, without the party's secret
/// variable.
fn word_command(arg0: Option<&OsStr>, words: &[OsString]) -> Command {
    let (program, arguments) = words
        .split_first()
        .expect("a form's words were read with a program first");
    let mut command = Command::new(program);
    if USES_COMMAND_GROUPS
        && let Some(arg0) = arg0
        && let Err(error) = name_program(&mut command, arg0)
    {
        write_error_line(&format!(
            "sidekicks-command-wrapper could not name the command: {error}"
        ));
    }
    command.args(arguments);
    without_party_secret(command)
}

/// `command` without the variable naming the party's secret descriptor, which only the wrapper
/// reads and the command never sees.
fn without_party_secret(mut command: Command) -> Command {
    command.env_remove(PARTY_SECRET_VARIABLE);
    command
}

/// Reports a command that could not start, answering `126`, as a shell does.
fn exec_failed(error: &io::Error) -> ExitCode {
    write_error_line(&format!(
        "sidekicks-command-wrapper could not start the command: {error}"
    ));
    ExitCode::from(126)
}

/// Joins the conversation's channel: its records and its requests, both `None`, the command then
/// run uncovered, when no channel is named or joining fails, which is said on standard error.
fn join_channel(
    launch: PartyLaunch<'_>,
    report_exit_early: bool,
) -> (SharedRecords, Option<PartyRequests>) {
    let (records, requests) = match launch.join(report_exit_early) {
        Ok(PartyStart::Joined(party)) => (Some(party.records), Some(party.requests)),
        Ok(PartyStart::Unchanneled) => (None, None),
        Err(error) => {
            write_error_line(&format!(
                "sidekicks-command-wrapper could not join its channel, so the command runs \
                 uncovered: {error}"
            ));
            (None, None)
        }
    };
    let records = Arc::new(Mutex::new(records));
    // The command's own processes that outlive their parent stay below the wrapper.
    if let Err(error) = take_in_orphans() {
        // The helper's first channel record must identify its command.
        write_error_line(&format!(
            "sidekicks-command-wrapper could not take in its command's orphans: {error}"
        ));
    }
    (records, requests)
}

/// Sends `record`; a failure is said on standard error, since the command runs on whether or not
/// the daemon hears of it.
fn send_record(records: &Mutex<Option<PartyRecords>>, record: &PartyRecord) {
    if let Some(records) = lock(records).as_mut()
        && let Err(error) = records.send(record)
    {
        write_error_line(&format!(
            "sidekicks-command-wrapper could not write a record: {error}"
        ));
    }
}

/// Tells the daemon what the wrapper could not do while its command runs on as it is: a record
/// when it joined its channel, else a line on standard error.
fn note(records: &Mutex<Option<PartyRecords>>, message: &str) {
    let mut records = lock(records);
    let sent = records.as_mut().map(|records| {
        records.send(&PartyRecord::Warning {
            message: format!("the command wrapper {message}"),
        })
    });
    if !matches!(sent, Some(Ok(()))) {
        write_error_line(&format!("sidekicks-command-wrapper {message}"));
    }
}

/// The record of the command's end with `status`.
fn exited_record(status: ExitStatus) -> PartyRecord {
    PartyRecord::Exited {
        exit_code: status.code(),
        signal: read_child_exit(&status, None).signal_number,
    }
}

/// Ends the wrapper as its command ended with `status`, saying on standard error where it could
/// not end by the command's signal, and answering the code it exits with then.
fn end_as_command_ended(status: ExitStatus) -> ExitCode {
    let (code, failure) = end_as_child_ended(status);
    if let Some(error) = failure {
        write_error_line(&format!(
            "sidekicks-command-wrapper could not end by its command's signal: {error}"
        ));
    }
    code
}

/// Hands each stop signal the wrapper receives to its command's process group from now on: before
/// the command starts, the signal's end is told and taken as the wrapper's own. Each orphan of the
/// command the wrapper took in is reaped as it ends, never the command, which `run_child` reaps.
fn pass_signals_to_group(
    state: &SharedState,
    records: &SharedRecords,
    server: bool,
) -> io::Result<()> {
    let (reaped_state, reaped_records) = (Arc::clone(state), Arc::clone(records));
    let reap_orphans = move || {
        // Held across the reap, as across the command's start and its reap, so the command is
        // never taken for an orphan.
        let state = lock(&reaped_state);
        let command = match *state {
            CommandState::Running { group } => Some(group),
            CommandState::NotStarted | CommandState::Reaped => None,
        };
        if let Err(error) = reap_taken_in_orphans_except(command) {
            note(
                &reaped_records,
                &format!("could not reap its command's orphans: {error}"),
            );
        }
    };
    let (state, signaled_records) = (Arc::clone(state), Arc::clone(records));
    let pass_on = move |signal| match *lock(&state) {
        CommandState::NotStarted => {
            send_record(
                &signaled_records,
                &PartyRecord::Exited {
                    exit_code: None,
                    signal: stop_signal_number(signal),
                },
            );
            let error = end_by_stop_signal(signal);
            write_error_line(&format!(
                "sidekicks-command-wrapper could not end by its signal: {error}"
            ));
        }
        CommandState::Running { group } => {
            // Loss of the server's channel is final, even when the server ignores hangup.
            let signal = if server { TerminalSignal::Kill } else { signal };
            if let Err(error) = signal_command_group(group, signal) {
                note(
                    &signaled_records,
                    &format!("could not pass a signal on: {error}"),
                );
            }
        }
        CommandState::Reaped => {}
    };
    handle_wrapper_signals(pass_on, reap_orphans)
}

/// Waits up to [`ACKNOWLEDGMENT_WAIT`] for acknowledgment, then without a deadline for `go`.
/// An unreadable request is reported through `records` and the wait goes on.
fn wait_for_go(
    requests: &mut PartyRequests,
    records: &Mutex<Option<PartyRecords>>,
    required: bool,
) -> GoWait {
    let mut deadline = Some(Instant::now() + ACKNOWLEDGMENT_WAIT);
    loop {
        match requests.next_request(deadline) {
            Ok(Some(DaemonRequest::Go {
                permit: _,
                memory_group,
                owner,
            })) => {
                return GoWait::Go {
                    is_covered: true,
                    memory_group,
                    owner,
                };
            }
            Ok(Some(DaemonRequest::Acknowledged {})) => {
                deadline = required.then(|| Instant::now() + prefix::LIMIT);
            }
            Ok(Some(DaemonRequest::Prefix { .. })) => return GoWait::Stopped,
            Ok(None) | Err(_) if required => return GoWait::Stopped,
            Ok(Some(DaemonRequest::Stop {})) => return GoWait::Stopped,
            Ok(Some(DaemonRequest::Answer { .. })) => {}
            Ok(None) => {
                write_error_line(
                    "sidekicks-command-wrapper: the daemon did not answer in time, so the command \
                     runs uncovered",
                );
                return GoWait::Go {
                    is_covered: false,
                    memory_group: None,
                    owner: None,
                };
            }
            Err(RequestError::Unreadable(error)) => {
                note(records, &format!("lost a request from the daemon: {error}"));
            }
            Err(RequestError::Watch(error)) => {
                write_error_line(&format!(
                    "sidekicks-command-wrapper could not read its requests, so the command \
                     runs uncovered: {error}"
                ));
                return GoWait::Go {
                    is_covered: false,
                    memory_group: None,
                    owner: None,
                };
            }
        }
    }
}

/// Ends the wrapper whose command the daemon stopped before it ran, as the daemon's stop of a
/// running command ends it: by a kill, or where that cannot be raised, with the code a shell reads
/// for one.
fn end_as_stopped() -> ExitCode {
    let error = end_by_stop_signal(TerminalSignal::Kill);
    write_error_line(&format!(
        "sidekicks-command-wrapper could not end by its stop: {error}"
    ));
    stop_signal_number(TerminalSignal::Kill)
        .and_then(|number| u8::try_from(128 + number).ok())
        .map_or(ExitCode::FAILURE, ExitCode::from)
}

/// Starts `command` as the wrapper's child leading a process group of its own, follows the
/// daemon's stops in `requests` where given, and tells and takes its end.
fn run_child(
    mut command: Command,
    state: &SharedState,
    records: &SharedRecords,
    requests: Option<PartyRequests>,
    owner: Option<PinnedProcess>,
) -> ExitCode {
    start_in_own_group(&mut command);
    let mut child = {
        let mut state = lock(state);
        match command.spawn() {
            Ok(child) => {
                *state = CommandState::Running { group: child.id() };
                child
            }
            Err(error) => return exec_failed(&error),
        }
    };
    let following = requests.is_some_and(|requests| {
        let (state, records) = (Arc::clone(state), Arc::clone(records));
        follow_stops(requests, Arc::clone(&records), owner.is_some(), move || {
            // Held until `Stopped` is sent, so the wait's `Exited` comes after it.
            let state = lock(&state);
            if let CommandState::Running { group } = *state {
                signal_command_group(group, TerminalSignal::Kill)?;
                send_record(&records, &PartyRecord::Stopped {});
            }
            Ok(())
        })
    });
    // The child stays unreaped until its state reads reaped, so no stop reaches a reused id.
    let exited = match owner {
        None => wait_for_exit(child.id(), None),
        Some(owner) => {
            let ended = following && matches!(wait_for_prefix(child.id(), &owner), Ok(true));
            // On owner loss kill this exact group. On the normal path also retire
            // survivors while their leader remains ours and cannot be reused.
            if signal_command_group(child.id(), TerminalSignal::Kill).is_err() && !ended {
                let _ = child.kill();
            }
            if ended {
                Ok(true)
            } else {
                wait_for_exit(
                    child.id(),
                    Some(crate::command::channel::stop::COMMAND_STOP_WAIT),
                )
                .and_then(|done| {
                    if done {
                        Ok(true)
                    } else {
                        Err(io::ErrorKind::TimedOut.into())
                    }
                })
            }
        }
    };
    let mut state = lock(state);
    *state = CommandState::Reaped;
    let waited = exited.and_then(|_| child.wait());
    match waited {
        Ok(status) => {
            send_record(records, &exited_record(status));
            end_as_command_ended(status)
        }
        Err(error) => {
            write_error_line(&format!(
                "sidekicks-command-wrapper lost its command: {error}"
            ));
            ExitCode::FAILURE
        }
    }
}

/// Follows the daemon's requests on a thread of its own, running `stop` at each `Stop`; a request
/// that cannot be read is told to the daemon through `records`.
fn follow_stops(
    mut requests: PartyRequests,
    records: SharedRecords,
    server: bool,
    stop: impl Fn() -> io::Result<()> + Send + 'static,
) -> bool {
    let followed = thread::Builder::new()
        .name("command requests".to_owned())
        .spawn(move || {
            loop {
                match requests.next_request(None) {
                    Ok(Some(DaemonRequest::Stop {})) => {
                        if let Err(error) = stop() {
                            write_error_line(&format!(
                                "sidekicks-command-wrapper could not stop its command: {error}"
                            ));
                        }
                    }
                    Ok(
                        Some(
                            DaemonRequest::Acknowledged {}
                            | DaemonRequest::Prefix { .. }
                            | DaemonRequest::Go { .. }
                            | DaemonRequest::Answer { .. },
                        )
                        | None,
                    ) => {}
                    Err(RequestError::Unreadable(error)) => {
                        note(
                            &records,
                            &format!("lost a request from the daemon: {error}"),
                        );
                    }
                    Err(RequestError::Watch(_)) if server => {
                        if let Err(error) = stop() {
                            note(
                                &records,
                                &format!("could not stop a protected server: {error}"),
                            );
                        }
                        return;
                    }
                    Err(RequestError::Watch(error)) => {
                        write_error_line(&format!(
                            "sidekicks-command-wrapper stopped reading its requests, so the \
                             daemon cannot stop the command: {error}"
                        ));
                        return;
                    }
                }
            }
        });
    if let Err(error) = &followed {
        if server {
            return false;
        }
        write_error_line(&format!(
            "sidekicks-command-wrapper cannot follow its requests, so the daemon cannot stop the \
             command: {error}"
        ));
    }
    followed.is_ok()
}

#[cfg(test)]
mod tests;
