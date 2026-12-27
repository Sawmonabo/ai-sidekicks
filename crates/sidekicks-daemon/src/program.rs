//! The `sidekicks-daemon` program's dispatch: what one run of the program is, read from the name it
//! was started by and then from its arguments. A link named for the clone's askpass, the command
//! wrapper or the command askpass runs that, before any runtime starts; otherwise the first words
//! choose a helper mode, `shell <daemon pid>`, `console <pid>`, `console input <pid>`, `environment
//! <marker>`, `banners`, `wsl [stop <process>]`, `mcp-stdio`, `index`,
//! `minidump <socket> <data identity> <socket folder identity>`,
//! `database copy`, `database backups [folder]`, `database restore select|check|apply|receipt …`,
//! `data erase`, `secrets move files [register]|keychain`, `secrets check keychain`,
//! `database shell`, `ingest measure|draw <file bytes>`, `hook git <hook name> …` or
//! `hook provider --provider <id> --event <event> [--hooks <file>]`.
//! With no words it runs in the person's login session. `system-service` runs the Mac's system
//! service, which runs while the person is logged out, and with `isolated-service` it is the
//! service on its own private home. Test builds also accept that home for offline erase,
//! backup listing and restore.

use std::ffi::{CString, OsString, c_int};
use std::io;
use std::path::Path;
use std::process::ExitCode;

use sidekicks_artifact::ingest_worker::{INGEST_MODE, run_ingest_worker};
use sidekicks_contracts::daemon::backup::{DATABASE_BACKUPS_MODE, DATABASE_RESTORE_MODE};
use sidekicks_contracts::daemon::data::DATA_ERASE_MODE;
use sidekicks_contracts::daemon::lifecycle::{SYSTEM_SERVICE_MODE, WSL_UNINSTALL_MODE};
use sidekicks_contracts::daemon::secrets_place::{
    SECRETS_KEYCHAIN_CHECK_MODE, SECRETS_MOVE_MODE, SECRETS_REGISTER_MODE,
};
use sidekicks_mcp::client::{STDIO_SERVER_MODE, run_stdio_server};
#[cfg(feature = "test-support")]
use sidekicks_platforms::ISOLATED_HOME_OPTION;
use sidekicks_platforms::{DaemonInstance, ISOLATED_SERVICE_MODE, run_command_console_helper};
use sidekicks_provider::command::askpass::{COMMAND_ASKPASS_PROGRAM_NAME, run_command_askpass};
use sidekicks_provider::command::wrapper::{COMMAND_WRAPPER_PROGRAM_NAME, run_command_wrapper};
use sidekicks_recovery::database_file::copy::{DATABASE_COPY_MODE, run_database_copy};
use sidekicks_recovery::database_file::sqlite_shell::DATABASE_SHELL_MODE;
use sidekicks_session::search::index::build_mode::{
    SEARCH_INDEX_BUILD_MODE, run_search_index_build,
};
use sidekicks_shell::console::{CONSOLE_MODE, run_console_mode};
use sidekicks_shell::mode::{SHELL_MODE, run_shell_mode};
use sidekicks_std::standard_error::write_error_line;
use sidekicks_workspace::clone::askpass::program::{GIT_ASKPASS_PROGRAM_NAME, run_git_askpass};

use crate::daemon::backup::offline::{restore_from_folder, run_backup_listing};
use crate::daemon::crash::monitor::{CRASH_MONITOR_MODE, run_crash_monitor};
use crate::daemon::login_shell_environment::printing::{ENVIRONMENT_MODE, run_environment_mode};
#[cfg(feature = "test-support")]
use crate::daemon::start::check_isolated_data_folder;
use crate::daemon::start::{ServiceStart, run_service};
use crate::data_acts::erase::mode::run_data_erase_mode;
use crate::data_acts::secrets_move::{run_keychain_check_mode, run_secrets_move_mode};
use crate::provider_hook::{PROVIDER_HOOK_MODE, run_provider_hook_mode};
use crate::provider_table::table_descriptor_lookup;

/// SQLite's own shell, run with C arguments, its first the program's name; it answers the shell's
/// exit code. `main` supplies it, since the shell is a C function only `main` may call.
pub type SqliteShell = fn(&[CString]) -> c_int;

/// Runs one run of the program, as its name and arguments choose, `run_sqlite_shell` running the
/// `database shell` mode; answers the run's exit code. An unknown mode exits 1 with why on
/// standard error.
pub fn run_daemon_program(run_sqlite_shell: SqliteShell) -> ExitCode {
    let mut arguments = std::env::args_os();
    let program_name = arguments.next().unwrap_or_default();
    let program_stem = Path::new(&program_name).file_stem();
    if program_stem.is_some_and(|stem| stem == GIT_ASKPASS_PROGRAM_NAME) {
        return run_git_askpass();
    }
    if program_stem.is_some_and(|stem| stem == COMMAND_ASKPASS_PROGRAM_NAME) {
        return run_command_askpass();
    }
    let arguments: Vec<OsString> = arguments.collect();
    if let Some(exit) = run_command_console_helper(&arguments) {
        return exit;
    }
    if program_stem.is_some_and(|stem| stem == COMMAND_WRAPPER_PROGRAM_NAME) {
        return run_command_wrapper(&table_descriptor_lookup());
    }
    if let [first, second, rest @ ..] = arguments.as_slice()
        && first == "hook"
        && second == "git"
    {
        return sidekicks_workspace::git::process::attribution::run_git_hook(rest);
    }
    if let [mode, home] = arguments.as_slice()
        && mode == ISOLATED_SERVICE_MODE
    {
        return with_isolated_home(Path::new(home), |instance| {
            run_service(&ServiceStart::Isolated(instance))
        });
    }
    #[cfg(feature = "test-support")]
    if let [option, home, tail @ ..] = arguments.as_slice()
        && option == ISOLATED_HOME_OPTION
    {
        return with_isolated_home(Path::new(home), |instance| {
            run_isolated_offline_mode(&instance, tail)
        });
    }
    let words: Vec<String> = arguments
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words.as_slice() {
        [] => run_service(&ServiceStart::LoginSession),
        [sidekicks_platforms::wsl::SERVER_MODE] => crate::daemon::wsl::run(),
        [
            sidekicks_platforms::wsl::SERVER_MODE,
            sidekicks_platforms::wsl::STOP_SERVER,
            record,
        ] => match sidekicks_platforms::wsl::stop_recorded_server(record) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                write_error_line(&format!("The WSL service could not stop: {error}"));
                ExitCode::FAILURE
            }
        },
        [first, second] if [*first, *second] == WSL_UNINSTALL_MODE => {
            crate::daemon::wsl::offline::uninstall()
        }
        [sidekicks_platforms::service::BANNERS_MODE] => crate::daemon::banners::run(),
        [SYSTEM_SERVICE_MODE] => run_service(&ServiceStart::SystemService),
        [
            mode @ (SHELL_MODE | sidekicks_platforms::ShellStart::SANDBOX_MODE),
            daemon_pid,
        ] => run_shell_mode(mode, daemon_pid),
        [STDIO_SERVER_MODE] => run_stdio_server(),
        [sidekicks_provider::driver::command_sandbox::stdio::PREFIX_TARGET] => {
            sidekicks_provider::command::wrapper::run_protected_target()
        }
        [sidekicks_provider::driver::command_sandbox::stdio::TERMINAL_MODE] => {
            sidekicks_shell::sandbox::run_sandbox_terminal()
        }
        [CONSOLE_MODE, rest @ ..] => run_console_mode(rest),
        [ENVIRONMENT_MODE, marker] => run_environment_mode(marker),
        [SEARCH_INDEX_BUILD_MODE, ..] => run_search_index_build(table_descriptor_lookup()),
        [INGEST_MODE, step, length] => run_ingest_worker(step, length),
        [CRASH_MONITOR_MODE, ..] => run_crash_monitor(&arguments[1..]),
        [first, second, ..] if [*first, *second] == DATABASE_COPY_MODE => run_database_copy(),
        [first, second] | [first, second, _] if [*first, *second] == DATABASE_BACKUPS_MODE => {
            run_backup_listing(arguments.get(2).map(Path::new), None)
        }
        [first, second, ..] if [*first, *second] == DATABASE_RESTORE_MODE => {
            restore_from_folder(&arguments[2..], None)
        }
        [first, second] if [*first, *second] == DATA_ERASE_MODE => run_data_erase_mode(None),
        [first, second, destination] if [*first, *second] == SECRETS_MOVE_MODE => {
            run_secrets_move_mode(destination, false)
        }
        [_, _, destination, _] if words == SECRETS_REGISTER_MODE => {
            run_secrets_move_mode(destination, true)
        }
        [first, second, third] if [*first, *second, *third] == SECRETS_KEYCHAIN_CHECK_MODE => {
            run_keychain_check_mode()
        }
        [first, second, ..] if [*first, *second] == DATABASE_SHELL_MODE => {
            run_database_shell(run_sqlite_shell, &program_name, &arguments[2..])
        }
        [first, second, "--provider", provider, "--event", event]
            if [*first, *second] == PROVIDER_HOOK_MODE =>
        {
            run_provider_hook_mode(provider, event, None)
        }
        [
            first,
            second,
            "--provider",
            provider,
            "--event",
            event,
            "--hooks",
            _,
        ] if [*first, *second] == PROVIDER_HOOK_MODE => {
            run_provider_hook_mode(provider, event, Some(Path::new(&arguments[7])))
        }
        _ => {
            write_error_line(&format!("sidekicks-daemon has no mode {}", words.join(" ")));
            ExitCode::FAILURE
        }
    }
}

/// Whether the dispatch above runs the `hook provider` mode a provider's hook command starts, so
/// a driver composes and trusts a hook that runs this program only while it does. The mode's arm
/// and this answer change together.
pub(crate) const fn dispatches_hook_mode() -> bool {
    true
}

fn with_isolated_home(home: &Path, run: impl FnOnce(DaemonInstance) -> ExitCode) -> ExitCode {
    match DaemonInstance::isolated(home) {
        Ok(instance) => run(instance),
        Err(error) => {
            write_error_line(&format!(
                "the isolated home {} cannot be used: {error}",
                home.display()
            ));
            ExitCode::FAILURE
        }
    }
}

#[cfg(feature = "test-support")]
fn run_isolated_offline_mode(instance: &DaemonInstance, arguments: &[OsString]) -> ExitCode {
    let home = instance
        .isolated_home()
        .expect("the isolated instance has a home");
    let data_folder = sidekicks_store::data_folder::data_folder(home);
    if let Err(error) = check_isolated_data_folder(&data_folder) {
        write_error_line(&format!(
            "the isolated data folder {} cannot be used: {error}",
            data_folder.display()
        ));
        return ExitCode::FAILURE;
    }
    match arguments {
        [first, second] if first == DATA_ERASE_MODE[0] && second == DATA_ERASE_MODE[1] => {
            run_data_erase_mode(Some(home))
        }
        [first, second] | [first, second, _]
            if first == DATABASE_BACKUPS_MODE[0] && second == DATABASE_BACKUPS_MODE[1] =>
        {
            run_backup_listing(arguments.get(2).map(Path::new), Some(home))
        }
        [first, second, rest @ ..]
            if first == DATABASE_RESTORE_MODE[0] && second == DATABASE_RESTORE_MODE[1] =>
        {
            restore_from_folder(rest, Some(home))
        }
        _ => {
            write_error_line(
                "an isolated home is supported for offline erase, backup listing and restore",
            );
            ExitCode::FAILURE
        }
    }
}

// Runs SQLite's shell with the program's name and `arguments`, each passed as the system's own
// bytes, its standard streams binary first, so a byte the shell reads or writes passes as it is;
// the shell's exit code is the run's, a code past a byte reading as a failure.
fn run_database_shell(
    run_sqlite_shell: SqliteShell,
    program_name: &OsString,
    arguments: &[OsString],
) -> ExitCode {
    if let Err(error) = sidekicks_platforms::set_binary_standard_streams() {
        write_error_line(&format!(
            "the database shell's standard streams could not be made binary: {error}"
        ));
        return ExitCode::FAILURE;
    }
    let shell_arguments: io::Result<Vec<CString>> = std::iter::once(program_name)
        .chain(arguments)
        .map(|argument| {
            let bytes = sidekicks_platforms::os_text_bytes(argument)?;
            CString::new(bytes.into_owned()).map_err(io::Error::from)
        })
        .collect();
    let shell_arguments = match shell_arguments {
        Ok(shell_arguments) => shell_arguments,
        Err(error) => {
            write_error_line(&format!(
                "the database shell's arguments cannot be passed: {error}"
            ));
            return ExitCode::FAILURE;
        }
    };
    u8::try_from(run_sqlite_shell(&shell_arguments)).map_or(ExitCode::FAILURE, ExitCode::from)
}
