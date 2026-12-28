//! The `sidekicks` program: its arguments, the one error boundary every run passes through, and
//! the process's end. A failure is reported on stderr as one `error: <message>` line, never on
//! stdout and never with a stack, and becomes the run's exit code; a daemon repairing its database
//! file is named in the words the app shows, its counts in the person's number format. A call
//! canceled after a Ctrl-C writes no line and ends the process as the Ctrl-C does.

use std::any::Any;
use std::error::Error;
use std::ffi::OsString;
use std::io::{self, Write};
use std::panic::{self, AssertUnwindSafe};
#[cfg(feature = "test-support")]
use std::path::PathBuf;

use clap::{CommandFactory as _, FromArgMatches as _, Parser, Subcommand};
use sidekicks_client::error::ClientError;
use sidekicks_contracts::daemon::recovery::{
    DaemonRepairingDetails, DaemonRepairingLinePart, describe_daemon_repairing_line,
};
#[cfg(feature = "test-support")]
use sidekicks_platforms::DaemonInstance;
use sidekicks_platforms::end_as_ctrl_c;
use sidekicks_platforms::wsl::{GuestCli, InteropDisabled};
use sidekicks_std::number::LocalNumberFormat;

use crate::command_context::CommandContext;
use crate::commands::account::{AccountCommand, run_account_command};
use crate::commands::agent::{AgentArgs, run_agent_command};
use crate::commands::crash::{CrashCommand, run_crash_command};
use crate::commands::daemon::{
    DaemonCommand, ServiceManager, ServiceRegistrationCommand, run_daemon_command,
};
use crate::commands::data::{DataCommand, run_data_command};
use crate::commands::device::{DeviceArgs, run_device_command};
use crate::commands::mcp::{McpArgs, run_mcp_command};
use crate::commands::open::{OpenArgs, open};
use crate::commands::provider_account::{ProviderCommand, run_provider_command};
use crate::commands::relay::{RelayArgs, run_relay_command};
use crate::commands::session::{SessionArgs, run_session_command};
use crate::commands::workflow::{WorkflowArgs, run_workflow_command};
use crate::connected_command::run_on_host;
use crate::exit_codes::{ExitCode, ProcessEnding, exit_code_for_failure};

/// The program's arguments; each command joins [`Command`].
#[derive(Debug, Parser)]
#[command(
    name = "sidekicks",
    version,
    about = "Drive AI Sidekicks sessions from the terminal.",
    arg_required_else_help = true
)]
pub(crate) struct Cli {
    /// The private home of an isolated daemon instance.
    #[cfg(feature = "test-support")]
    #[arg(long, global = true, hide = true, value_name = "PATH")]
    isolated_home: Option<PathBuf>,
    /// The command to run.
    #[command(subcommand)]
    command: Command,
}

/// The program's commands.
#[derive(Debug, Subcommand)]
enum Command {
    /// Manage the hosted account.
    #[command(subcommand)]
    Account(AccountCommand),
    /// Manage saved agents.
    Agent(AgentArgs),
    /// Read the crash reports this computer keeps.
    #[command(subcommand)]
    Crash(CrashCommand),
    /// Read and drive the background service.
    #[command(subcommand)]
    Daemon(DaemonCommand),
    /// Act on everything the background service keeps.
    #[command(subcommand)]
    Data(DataCommand),
    /// Manage linked devices and Remote Control.
    Device(DeviceArgs),
    /// Manage MCP servers and their tools.
    Mcp(McpArgs),
    /// Open a sidekicks:// address in the app.
    Open(OpenArgs),
    /// Manage provider accounts and usage.
    #[command(subcommand)]
    Provider(ProviderCommand),
    /// Recover this computer's connection to the relay.
    Relay(RelayArgs),
    /// List, inspect and follow local sessions, create one or send a message.
    Session(SessionArgs),
    /// Manage saved workflows and their runs.
    Workflow(WorkflowArgs),
}

/// Runs the program over `args` (the program's name first) and answers how the process ends. Help
/// and the version go to stdout; a refused argument, a bare `sidekicks` among them, goes to stderr
/// with its usage and exits 64; a command's failure or panic goes through [`report_failure`], a
/// panic with no output of its own, since the command's panic hook writes nothing. That hook is
/// the process's own while the command runs, so this crate's tests run under nextest, one process
/// each.
pub(crate) fn run_program<Output: Write, ErrorOutput: Write>(
    args: impl IntoIterator<Item = OsString>,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> ProcessEnding {
    let args: Vec<_> = args.into_iter().collect();
    let guest = GuestCli::installed();
    let cli = match parse_arguments(args.iter().cloned(), matches!(&guest, Ok(Some(_)))) {
        Ok(cli) => cli,
        // A mistyped token flag or extra pasted code can end up in clap's rejected
        // argument. Keep the usage error without quoting those arguments.
        Err(refusal)
            if refusal.use_stderr()
                && args.iter().any(|arg| arg == "provider")
                && args
                    .iter()
                    .any(|arg| arg == "code" || arg.as_encoded_bytes().starts_with(b"--token")) =>
        {
            let safe = Cli::command().error(
                refusal.kind(),
                "Check sidekicks provider account --help · Enter tokens and codes only at \
                 the hidden prompt or through standard input",
            );
            return report_parse_refusal(&safe, context);
        }
        Err(refusal)
            if refusal.use_stderr()
                && args.get(1).is_some_and(|arg| arg == "relay")
                && args.iter().any(|arg| arg == "repin") =>
        {
            let safe = Cli::command().error(
                refusal.kind(),
                "Run sidekicks relay repin --force and paste the new hash when asked",
            );
            return report_parse_refusal(&safe, context);
        }
        Err(refusal) if refusal.use_stderr() && args.get(1).is_some_and(|arg| arg == "mcp") => {
            let safe = Cli::command().error(
                refusal.kind(),
                "Check sidekicks mcp --help · Supply MCP settings in a file or pipe them \
                 to standard input",
            );
            return report_parse_refusal(&safe, context);
        }
        Err(refusal)
            if refusal.use_stderr()
                && args.get(1).is_some_and(|arg| arg == "session")
                && args.iter().any(|arg| arg == "create" || arg == "send") =>
        {
            let safe = Cli::command().error(
                refusal.kind(),
                "Check sidekicks session --help · Supply the request in a file or pipe it \
                 to standard input",
            );
            return report_parse_refusal(&safe, context);
        }
        Err(refusal) => return report_parse_refusal(&refusal, context),
    };
    #[cfg(feature = "test-support")]
    {
        context.instance = match cli.isolated_home.as_deref() {
            None => DaemonInstance::Account,
            Some(home) => match DaemonInstance::isolated(home) {
                Ok(instance) => instance,
                Err(error) => {
                    let refusal = Cli::command().error(
                        clap::error::ErrorKind::InvalidValue,
                        format!("invalid --isolated-home {}: {error}", home.display()),
                    );
                    return report_parse_refusal(&refusal, context);
                }
            },
        };
    }
    let checking = matches!(
        &cli.command,
        Command::Daemon(DaemonCommand::Update { check: true })
    );
    let default_hook = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
        let guest = guest?.filter(|_| context.instance.isolated_home().is_none());
        run_command(cli.command, &args[1..], guest, context)
    }));
    panic::set_hook(default_hook);
    let ending = match outcome {
        Ok(Ok(code)) => ProcessEnding::Exit(code),
        Ok(Err(failure)) => report_failure(&failure, context),
        Err(payload) => report_failure(&panic_failure(payload.as_ref()), context),
    };
    // The availability check has a script-facing three-way result. A closed
    // output pipe and a terminal interrupt keep their normal shell endings.
    match ending {
        ProcessEnding::Exit(code)
            if checking
                && !matches!(
                    code,
                    ExitCode::Success | ExitCode::UpdateAvailable | ExitCode::BrokenPipe
                ) =>
        {
            ProcessEnding::Exit(ExitCode::Unhealthy)
        }
        ProcessEnding::Exit(_) | ProcessEnding::CtrlC => ending,
    }
}

/// The program's arguments read against its command tree, which holds `daemon install` and
/// `uninstall` only where this system registers the service, so elsewhere clap refuses them as
/// unknown and its help leaves them out. Fails with clap's refusal, help or version.
fn parse_arguments(
    args: impl IntoIterator<Item = OsString>,
    is_guest: bool,
) -> Result<Cli, clap::Error> {
    let registration = ServiceManager::local();
    let mut command = Cli::command();
    let signed_out = "while-signed-out";
    let offers_signed_out =
        is_guest || registration.is_some_and(ServiceManager::offers_signed_out_install);
    if registration.is_some() {
        command = command.mut_subcommand("daemon", ServiceRegistrationCommand::augment_subcommands);
        if offers_signed_out {
            command = command.mut_subcommand("daemon", |daemon| {
                daemon.mut_subcommand("install", |install| {
                    install.arg(
                        clap::Arg::new(signed_out)
                            .long(signed_out)
                            .action(clap::ArgAction::SetTrue)
                            .help("Keep the background service running while you are logged out."),
                    )
                })
            });
        }
    }
    let mut matches = command.try_get_matches_from_mut(args)?;
    if let Some(registration) = registration
        && let Some(("daemon", daemon)) = matches.subcommand()
        && daemon
            .subcommand_name()
            .is_some_and(ServiceRegistrationCommand::has_subcommand)
    {
        let mut registration_command = ServiceRegistrationCommand::from_arg_matches(daemon)
            .map_err(|refusal| refusal.format(&mut command))?;
        if let ServiceRegistrationCommand::Install(install) = &mut registration_command
            && offers_signed_out
            && let Some(options) = daemon.subcommand_matches("install")
        {
            install.while_signed_out = options.get_flag(signed_out);
        }
        return Ok(Cli {
            #[cfg(feature = "test-support")]
            isolated_home: matches.remove_one("isolated_home"),
            command: Command::Daemon(DaemonCommand::Registration(
                registration,
                registration_command,
            )),
        });
    }
    Cli::from_arg_matches_mut(&mut matches).map_err(|refusal| refusal.format(&mut command))
}

/// Runs one command and answers the exit code its run ends with.
fn run_command<Output: Write, ErrorOutput: Write>(
    command: Command,
    arguments: &[OsString],
    guest: Option<GuestCli>,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    if context.instance.isolated_home().is_some()
        && matches!(
            command,
            Command::Open(_)
                | Command::Daemon(DaemonCommand::Registration(..) | DaemonCommand::Update { .. })
        )
    {
        return Err(Cli::command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                "this command requires the account daemon and cannot use --isolated-home",
            )
            .into());
    }
    if let Some(guest) = guest {
        // Only a parsed command may cross to Windows. The guest never runs a local
        // service manager or opens the Linux account's offline storage.
        match &command {
            Command::Daemon(
                daemon @ (DaemonCommand::Registration(..)
                | DaemonCommand::Update { .. }
                | DaemonCommand::Start(_)
                | DaemonCommand::Restart(_)
                | DaemonCommand::Stop(_)
                | DaemonCommand::Bridge {
                    distribution: Some(_),
                }),
            ) => {
                return run_on_host(guest, daemon.host_arguments(guest, arguments));
            }
            Command::Data(DataCommand::Erase(_)) => {
                return run_on_host(guest, async { Ok(arguments.to_vec()) });
            }
            Command::Data(DataCommand::Restore(restore)) => {
                return restore.run_on_host(guest);
            }
            Command::Account(_)
            | Command::Agent(_)
            | Command::Crash(_)
            | Command::Daemon(
                DaemonCommand::Status(_) | DaemonCommand::Bridge { distribution: None },
            )
            | Command::Data(DataCommand::Export(_))
            | Command::Device(_)
            | Command::Mcp(_)
            | Command::Open(_)
            | Command::Provider(_)
            | Command::Relay(_)
            | Command::Session(_)
            | Command::Workflow(_) => {}
        }
    }
    match command {
        Command::Account(command) => run_account_command(&command, guest, context),
        Command::Agent(args) => run_agent_command(&args, guest, context),
        Command::Crash(command) => run_crash_command(&command, guest, context),
        Command::Daemon(command) => run_daemon_command(&command, guest, context),
        Command::Data(command) => run_data_command(&command, guest, context),
        Command::Device(args) => run_device_command(&args, guest, context),
        Command::Mcp(args) => run_mcp_command(&args, guest, context),
        Command::Open(args) => open(&args, guest),
        Command::Provider(command) => run_provider_command(&command, guest, context),
        Command::Relay(args) => run_relay_command(&args, guest, context),
        Command::Session(args) => run_session_command(&args, guest, context),
        Command::Workflow(args) => run_workflow_command(&args, guest, context),
    }
}

/// Writes clap's help, version or refusal to the stream clap names for it, in clap's styles when
/// that stream shows them: exit 0 for help and the version, 64 for a refusal, 141 when that
/// stream's reader went away.
fn report_parse_refusal<Output: Write, ErrorOutput: Write>(
    refusal: &clap::Error,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> ProcessEnding {
    let rendered = refusal.render();
    let render = |is_styled: bool| {
        if is_styled {
            rendered.ansi().to_string()
        } else {
            rendered.to_string()
        }
    };
    let (written, code) = if refusal.use_stderr() {
        let text = render(context.is_stderr_styled);
        (write_all(&mut context.stderr, &text), ExitCode::Usage)
    } else {
        let code = if refusal.exit_code() == 0 {
            ExitCode::Success
        } else {
            ExitCode::Usage
        };
        let text = render(context.is_stdout_styled);
        (write_all(&mut context.stdout, &text), code)
    };
    match written {
        Ok(()) => ProcessEnding::Exit(code),
        Err(error) => report_failure(&error.into(), context),
    }
}

/// The one error boundary: writes `error: <message>` to stderr and answers how the run ends. A
/// command's argument refused as clap refuses one is written as clap writes it, with its usage. A
/// daemon number with no exit code adds its own line and exits 70; a closed output pipe exits 141
/// with nothing written, since no one is left to read it; a call canceled after a Ctrl-C takes the
/// Ctrl-C ending with nothing written, as the terminal already shows the Ctrl-C.
pub(crate) fn report_failure<Output: Write, ErrorOutput: Write>(
    failure: &anyhow::Error,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> ProcessEnding {
    if let Some(refusal) = failure
        .chain()
        .find_map(|cause| cause.downcast_ref::<clap::Error>())
    {
        return report_parse_refusal(refusal, context);
    }
    // The terminal pane also reads this exact diagnostic from its bridge command.
    if failure.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
            .is_some_and(<dyn Error + Send + Sync>::is::<InteropDisabled>)
    }) {
        return ProcessEnding::Exit(write_error_lines(
            &format!("{InteropDisabled}\n"),
            ExitCode::Unavailable,
            context,
        ));
    }
    let (code, lines) = match exit_code_for_failure(failure) {
        Ok(ProcessEnding::CtrlC) => return ProcessEnding::CtrlC,
        Ok(ProcessEnding::Exit(ExitCode::BrokenPipe)) => {
            return ProcessEnding::Exit(ExitCode::BrokenPipe);
        }
        Ok(ProcessEnding::Exit(code)) => (code, format!("error: {}\n", describe_failure(failure))),
        Err(unmapped) => (
            ExitCode::Software,
            format!("error: {}\nerror: {unmapped}\n", describe_failure(failure)),
        ),
    };
    ProcessEnding::Exit(write_error_lines(&lines, code, context))
}

/// The failure's message: the repair's line when the daemon refused as `daemon.repairing`, its
/// counts in the person's number format, else every cause in the failure's chain.
fn describe_failure(failure: &anyhow::Error) -> String {
    match repairing_details(failure) {
        Some(details) => describe_repairing(details),
        None => format!("{failure:#}"),
    }
}

/// The repair's details when the failure's first client error is the `daemon.repairing` refusal;
/// a detail that does not read as the refusal's reads as no count.
fn repairing_details(failure: &anyhow::Error) -> Option<DaemonRepairingDetails> {
    let client_error = failure
        .chain()
        .find_map(|cause| cause.downcast_ref::<ClientError>())?;
    let ClientError::Remote(remote) = client_error else {
        return None;
    };
    remote.repairing_details()
}

/// The line naming a daemon repairing its database file, in the words the app shows, its counts
/// in the person's number format.
pub(crate) fn describe_repairing(details: DaemonRepairingDetails) -> String {
    write_repairing_line(
        describe_daemon_repairing_line(details.progress),
        &LocalNumberFormat::read(),
    )
}

/// The repair's line from its parts, each count written in `numbers`' format.
fn write_repairing_line(
    parts: Vec<DaemonRepairingLinePart>,
    numbers: &LocalNumberFormat,
) -> String {
    parts
        .into_iter()
        .map(|part| match part {
            DaemonRepairingLinePart::Words(words) => words,
            DaemonRepairingLinePart::Count(count) => numbers.count(count),
        })
        .collect()
}

/// Ends the process as `ending` asks, answering the exit code for `main` to return: an exit's own
/// code, and for the Ctrl-C ending, once both streams are flushed (since nothing runs after it),
/// the process ends as a Ctrl-C ends it, a flush that failed for a reason other than a reader gone
/// away written to stderr first. Answers only when that ending fails, with its line on stderr and
/// 70.
pub(crate) fn end_process<Output: Write, ErrorOutput: Write>(
    ending: ProcessEnding,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> ExitCode {
    match ending {
        ProcessEnding::Exit(code) => code,
        ProcessEnding::CtrlC => {
            let flushed = context.stdout.flush().and_then(|()| context.stderr.flush());
            // A reader gone away loses only output no one is left to read; any other lost output
            // is named, and the command still ends as a Ctrl-C does, so a script running it stops.
            if let Err(error) = flushed
                && error.kind() != io::ErrorKind::BrokenPipe
            {
                write_error_lines(&format!("error: {error}\n"), ExitCode::Software, context);
            }
            let failure = end_as_ctrl_c();
            let lines = format!("error: the command could not end as a Ctrl-C does: {failure}\n");
            write_error_lines(&lines, ExitCode::Software, context)
        }
    }
}

/// Writes `lines` to stderr and answers `code`, or 141 when stderr's reader went away, as a broken
/// stdout decides it, or 70 when the write failed otherwise.
fn write_error_lines<Output: Write, ErrorOutput: Write>(
    lines: &str,
    code: ExitCode,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> ExitCode {
    match write_all(&mut context.stderr, lines) {
        Ok(()) => code,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::BrokenPipe,
        Err(_) => ExitCode::Software,
    }
}

fn write_all(stream: &mut impl Write, text: &str) -> io::Result<()> {
    stream.write_all(text.as_bytes())?;
    stream.flush()
}

/// A caught panic as a failure, with its message when it carried one.
fn panic_failure(payload: &(dyn Any + Send)) -> anyhow::Error {
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message");
    anyhow::anyhow!("the command failed unexpectedly: {message}")
}

#[cfg(test)]
#[test]
fn a_backup_name_cannot_redirect_a_guest_restore_to_the_linux_service() {
    for name in ["--help", "-h", "--isolated-home", "--isolated-home=folder"] {
        let restore = ["sidekicks", "data", "restore", "--yes", "--", name].map(OsString::from);
        let cli = parse_arguments(restore, true).expect("a positional backup name");
        assert!(matches!(
            cli.command,
            Command::Data(DataCommand::Restore(_))
        ));
        #[cfg(feature = "test-support")]
        assert!(cli.isolated_home.is_none());
        let options = ["sidekicks", "data", "restore", name].map(OsString::from);
        assert!(parse_arguments(options, true).is_err());
    }
}
