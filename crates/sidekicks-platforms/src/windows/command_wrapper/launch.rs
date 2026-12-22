//! Native process creation for tools using pipes or a pseudo console.

use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind};
use std::os::windows::io::{AsHandle, AsRawHandle as _, OwnedHandle};
use std::os::windows::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::{Arc, Mutex, PoisonError};

use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Console::HPCON;
use windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, INFINITE, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST, ResumeThread, WaitForSingleObject,
};

use crate::relayed_terminal::RelayedTerminalObserver;
use crate::windows::command_party::duplicate_standard_handles;
use crate::windows::pinned_process::{end_job_processes, read_exit_code};
use crate::windows::process_containment::{create_kill_on_close_job, set_job_limits};
use crate::windows::process_start::attributes::AttributeList;
use crate::windows::process_start::environment::{
    command_environment, compose_environment_block, find_environment_value,
};
use crate::windows::process_start::launch::{
    LaunchedProcess, ProcessLaunch, compose_checked_command_line, launch_extended_process,
};
use crate::windows::tool_memory_cap::open_memory_job;
use crate::windows::wide_text::{refuse_nul, wide_text};

/// A suspended tool and the job owning its descendants.
pub(crate) struct ConsoleCommand {
    /// The native process handle, which pins its identity until the wrapper has cleaned up.
    pub(crate) process: OwnedHandle,
    /// The main thread, still suspended until the wrapper publishes the process id.
    pub(crate) thread: OwnedHandle,
    /// Its one private job inside the executor's job, with no breakaway.
    pub(crate) job: OwnedHandle,
    /// The id of the new command.
    pub(crate) id: u32,
}

/// Starts a suspended command in its own job, inside any memory cap and executor jobs.
/// The caller keeps the console open through the start, or passes none for piped commands.
pub(crate) fn start(
    command: &Command,
    argument_zero: Option<&OsStr>,
    console: Option<HPCON>,
    memory_group: Option<&str>,
) -> io::Result<ConsoleCommand> {
    let cwd = command.get_current_dir();
    let environment = command_environment(command);
    let program = locate_program(command.get_program(), cwd, &environment)?;
    let argument_zero = argument_zero.unwrap_or(program.as_os_str());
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
    let memory_job = memory_group.map(open_memory_job).transpose()?;
    let jobs = memory_job
        .iter()
        .chain(std::iter::once(&job))
        .map(AsHandle::as_handle)
        .collect::<Vec<_>>();
    let inherited = console
        .is_none()
        .then(duplicate_standard_handles)
        .transpose()?;
    let streams = inherited
        .as_ref()
        .map(|handles| handles.each_ref().map(AsHandle::as_handle));
    let mut attributes = AttributeList::new(2)?;
    if let Some(console) = &console {
        attributes.attach_pseudo_console(console)?;
    }
    if let Some(streams) = &streams {
        attributes.update(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, streams)?;
    }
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
            CREATE_SUSPENDED
                | if console.is_none() {
                    CREATE_NO_WINDOW
                } else {
                    0
                },
            streams,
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

/// Inherits the three pipe handles without opening a terminal. Stops target the private job,
/// and an ordinary exit leaves any detached children covered by the outer limit.
pub(crate) fn run_piped(
    command: &Command,
    argument_zero: Option<&OsStr>,
    memory_group: Option<&str>,
    observer: &Arc<dyn RelayedTerminalObserver>,
) -> io::Result<ExitStatus> {
    let ConsoleCommand {
        process,
        thread,
        job,
        ..
    } = start(command, argument_zero, None, memory_group)?;
    let running = Arc::new(Mutex::new(Some(job)));
    observer.started();
    // SAFETY: the command's primary thread is still suspended.
    if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
        return Err(io::Error::last_os_error());
    }
    // Serialize the stop acknowledgment with the leader's exit. Once the wait takes the
    // job, a late stop cannot kill a detached descendant or follow the exit record.
    let targeted = Arc::downgrade(&running);
    observer.follow_stops(Box::new(move |acknowledge| {
        if let Some(targeted) = targeted.upgrade() {
            let target = targeted.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(job) = target.as_ref()
                && end_job_processes(job)?
            {
                acknowledge();
            }
        }
        Ok(())
    }));
    // SAFETY: the process handle remains open until this wait returns.
    if unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
        return Err(io::Error::last_os_error());
    }
    let job = running
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .expect("the command owns its job until this wait");
    let status = ExitStatus::from_raw(read_exit_code(process.as_handle())?);
    set_job_limits(job.as_handle(), 0)?;
    observer.exited(status);
    Ok(status)
}

// Resolve the application through the command's PATH and PATHEXT before passing it to the loader.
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
    let extensions = find_environment_value(environment, OsStr::new("PATHEXT"))
        .unwrap_or_else(|| OsStr::new(".EXE"));
    let path = find_environment_value(environment, OsStr::new("PATH"));
    for directory in path.into_iter().flat_map(env::split_paths) {
        let candidate = working_folder.join(directory).join(program);
        if candidate.exists() {
            return Ok(candidate);
        }
        for extension in env::split_paths(extensions) {
            let extension = extension.as_os_str().to_str().unwrap_or_default();
            let candidate =
                candidate.with_extension(extension.strip_prefix('.').unwrap_or(extension));
            if candidate.exists() {
                return Ok(candidate);
            }
        }
    }
    Ok(working_folder.join(program))
}
