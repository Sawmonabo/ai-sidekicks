//! Native process creation for a command attached to the wrapper's pseudo console.

use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind};
use std::os::windows::io::{AsHandle as _, OwnedHandle};
use std::path::{Path, PathBuf};
use std::process::Command;

use windows_sys::Win32::System::Console::HPCON;
use windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
use windows_sys::Win32::System::Threading::{CREATE_SUSPENDED, PROC_THREAD_ATTRIBUTE_JOB_LIST};

use crate::windows::executable_file::is_executable_file;
use crate::windows::process_containment::create_kill_on_close_job;
use crate::windows::process_start::attributes::AttributeList;
use crate::windows::process_start::environment::{
    command_environment, compose_environment_block, find_environment_value,
};
use crate::windows::process_start::launch::{
    LaunchedProcess, ProcessLaunch, compose_checked_command_line, launch_extended_process,
};
use crate::windows::wide_text::{refuse_nul, wide_text};

/// A process started in the inner console and the job owning its descendants.
pub(super) struct ConsoleCommand {
    /// The native process handle, which pins its identity until the wrapper has cleaned up.
    pub(super) process: OwnedHandle,
    /// The main thread, still suspended until the wrapper publishes the process id.
    pub(super) thread: OwnedHandle,
    /// Its one private job inside the executor's job, with no breakaway.
    pub(super) job: OwnedHandle,
    /// The id of the command attached to the inner console.
    pub(super) id: u32,
}

/// Starts the requested executable attached to `console` with its own descendant job.
/// The executor's job remains an ancestor. No wrapper handle is inherited.
pub(super) fn start(
    command: &Command,
    argument_zero: Option<&OsStr>,
    console: &HPCON,
) -> io::Result<ConsoleCommand> {
    let cwd = command.get_current_dir();
    let environment = command_environment(command);
    let program = locate_program(command.get_program(), cwd, &environment)?;
    let argument_zero = argument_zero.unwrap_or_else(|| command.get_program());
    let mut command_line = compose_checked_command_line(argument_zero, command.get_args())?;
    let mut program = wide_text(program.as_os_str())?;
    program.push(0);
    let environment = compose_environment_block(&environment)?;
    let working_folder = cwd
        .map(|directory| {
            let mut wide = wide_text(directory.as_os_str())?;
            wide.push(0);
            Ok::<_, io::Error>(wide)
        })
        .transpose()?;

    let job = create_kill_on_close_job(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
    let jobs = [job.as_handle()];
    let mut attributes = AttributeList::new(2)?;
    attributes.attach_pseudo_console(console)?;
    attributes.update(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;

    // SAFETY: neither start supplies raw security attributes.
    let LaunchedProcess {
        process,
        thread,
        id,
    } = unsafe {
        launch_extended_process(
            ProcessLaunch {
                program: &program,
                command_line: &mut command_line,
                environment: Some(&environment),
                working_folder: working_folder.as_deref(),
                process_security: None,
                thread_security: None,
            },
            &attributes,
            CREATE_SUSPENDED,
            None,
        )
    }?;
    drop(attributes);
    Ok(ConsoleCommand {
        process,
        thread,
        job,
        id,
    })
}

// Resolve the application independently of argv[0]; the loader must never interpret argv[0].
fn locate_program(
    program: &OsStr,
    cwd: Option<&Path>,
    environment: &[(OsString, OsString)],
) -> io::Result<PathBuf> {
    refuse_nul(program)?;
    let program = Path::new(program);
    if program.file_name().is_none() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "the command has no executable name",
        ));
    }
    let working_folder = cwd.map_or_else(env::current_dir, std::path::absolute)?;
    if program.components().count() != 1
        || program
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .any(|byte| matches!(byte, b'/' | b'\\'))
    {
        return Ok(resolve_native_extension(working_folder.join(program)));
    }

    let extensions = find_environment_value(environment, OsStr::new("PATHEXT"))
        .unwrap_or_else(|| OsStr::new(".EXE"));
    let path = find_environment_value(environment, OsStr::new("PATH"));
    for directory in path.into_iter().flat_map(env::split_paths) {
        let candidate = working_folder.join(directory).join(program);
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
        for extension in env::split_paths(extensions) {
            let extension = extension.as_os_str();
            let extension = extension.to_str().unwrap_or_default();
            let candidate =
                candidate.with_extension(extension.strip_prefix('.').unwrap_or(extension));
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }
    // When the supplied PATH has no match, leave the bare path to the native loader.
    Ok(resolve_native_extension(program.to_owned()))
}

fn resolve_native_extension(path: PathBuf) -> PathBuf {
    if path.extension().is_none() && !is_executable_file(&path) {
        path.with_extension("exe")
    } else {
        path
    }
}
