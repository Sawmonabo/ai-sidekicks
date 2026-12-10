//! Starts lasting children with `CreateProcessW` and passes only the supplied standard handles.
//! Each child gets a named job so a later daemon can end its tree. The account service may leave
//! the starter's job. An isolated service stays in its caller's job.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::{self, ErrorKind};
use std::os::windows::io::{AsHandle as _, FromRawHandle as _, OwnedHandle};
use std::os::windows::process::ExitStatusExt as _;
use std::process::ExitStatus;
use std::sync::Arc;

use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, FALSE, GetLastError, SetLastError};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::JobObjects::{CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST,
};

use crate::lasting_child::{LastingChild, LastingCommand};
use crate::windows::handle_wait::HandleWait;
use crate::windows::null_device::NULL_DEVICE_PATH;
use crate::windows::pinned_process::{
    PinnedProcess, current_process, is_process_in_job, read_exit_code,
};
use crate::windows::process_containment::set_job_limits;
use crate::windows::process_start::attributes::AttributeList;
use crate::windows::process_start::environment::compose_environment_block;
use crate::windows::process_start::handles::duplicate_inheritable;
use crate::windows::process_start::launch::{
    LaunchedProcess, ProcessLaunch, compose_checked_command_line, launch_extended_process,
};
use crate::windows::process_user::UserOnlyDescriptor;
use crate::windows::wide_text::wide_text;

// The start of every lasting child's job name; random bytes follow it.
const JOB_NAME_PREFIX: &str = "ai-sidekicks-lasting-";

// The random bytes in a job name.
const JOB_NAME_RANDOM_BYTES: usize = 16;

#[derive(Clone, Copy)]
enum ParentJobPolicy {
    BreakAway,
    Inherit,
}

/// Starts `command` as a child that outlives its starter, then pins it and reads its record: it
/// breaks away from any job its starter runs in and joins a new job of its own, named at random in
/// its record and open only to this user, with no kill on its handle's close, so a later daemon
/// opens it by name and ends the whole tree; it has a console of its own with no window, which a
/// console program it starts inherits, and inherits only its standard handles, so it never holds a
/// pipe the daemon's starter waits on. Runs on the caller's one blocking thread for starts: the
/// daemon's spawner thread, the `spawner` module's [`crate::Spawner`], or the `sidekicks`
/// command's; the two inheritable copies of those handles live in the starter until this returns,
/// and a start on another thread meanwhile would inherit them. Fails with the system's error from
/// the start, a refused breakaway among them, never retried inside the daemon's job; with
/// `AlreadyExists` when a job of the drawn name exists; or from the pin, which ends the job first.
pub fn spawn_lasting_child(command: LastingCommand) -> io::Result<LastingChild> {
    spawn_in_job(command, ParentJobPolicy::BreakAway)
}

/// Starts `command` in its own job inside the caller's containment, with the same private
/// handles and hidden console as [`spawn_lasting_child`]. Fails if the system refuses the start
/// or the child cannot be pinned.
pub fn spawn_isolated_lasting_child(command: LastingCommand) -> io::Result<LastingChild> {
    spawn_in_job(command, ParentJobPolicy::Inherit)
}

/// Whether `name` has the shape every lasting child's job name has: the prefix, then the random
/// bytes as lowercase hex.
pub(crate) fn is_lasting_job_name(name: &str) -> bool {
    name.strip_prefix(JOB_NAME_PREFIX).is_some_and(|random| {
        random.len() == 2 * JOB_NAME_RANDOM_BYTES
            && random
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn spawn_in_job(command: LastingCommand, policy: ParentJobPolicy) -> io::Result<LastingChild> {
    let (job, job_name) = create_named_job(policy)?;
    let null_device = OpenOptions::new()
        .read(true)
        .write(true)
        .open(NULL_DEVICE_PATH)?;
    let standard_stream = duplicate_inheritable(null_device.as_handle())?;
    let error_output = duplicate_inheritable(command.error_output.as_handle())?;
    drop(command.error_output);
    let mut program = wide_text(command.program.as_os_str())?;
    let mut command_line = compose_checked_command_line(
        command.program.as_os_str(),
        command.arguments.iter().map(OsStr::new),
    )?;
    program.push(0);
    let environment = compose_environment_block(&command.environment)?;
    let mut working_folder = wide_text(command.working_folder.as_os_str())?;
    working_folder.push(0);

    let jobs = [job.as_handle()];
    let inherited = [standard_stream.as_handle(), error_output.as_handle()];
    let mut attributes = AttributeList::new(2)?;
    attributes.update(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;
    attributes.update(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &inherited)?;

    let mut flags = CREATE_NO_WINDOW;
    if matches!(policy, ParentJobPolicy::BreakAway) && is_process_in_job(current_process(), None)? {
        flags |= CREATE_BREAKAWAY_FROM_JOB;
    }
    // SAFETY: neither start supplies raw security attributes.
    let LaunchedProcess {
        process: process_handle,
        thread: _thread,
        id,
    } = unsafe {
        launch_extended_process(
            ProcessLaunch {
                program: &program,
                command_line: &mut command_line,
                environment: Some(&environment),
                working_folder: Some(&working_folder),
                process_security: None,
                thread_security: None,
            },
            &attributes,
            flags,
            Some([
                standard_stream.as_handle(),
                standard_stream.as_handle(),
                error_output.as_handle(),
            ]),
        )
    }?;
    drop(attributes);
    let process = PinnedProcess {
        id,
        process: Some(Arc::new(process_handle)),
        job: Some(job_name),
        job_handle: Some(Arc::new(job)),
    };
    let record = match process.record() {
        Ok(Some(record)) => record,
        read => {
            // Nothing unrecorded outlives the start.
            if let Err(error) = process.terminate_job() {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the unrecorded lasting child's job could not be ended"
                );
            }
            return Err(read
                .err()
                .unwrap_or_else(|| io::Error::other("the child ended as it started")));
        }
    };
    let waited = Arc::clone(
        process
            .process
            .as_ref()
            .expect("a started child is held by its handle"),
    );
    Ok(LastingChild {
        process,
        record,
        exit: Box::pin(wait_for_exit(waited)),
    })
}

// An account daemon can launch lasting children outside its job. An isolated daemon's job also
// holds its descendants.
fn create_named_job(policy: ParentJobPolicy) -> io::Result<(OwnedHandle, String)> {
    let mut random = [0_u8; JOB_NAME_RANDOM_BYTES];
    getrandom::fill(&mut random).map_err(io::Error::other)?;
    let mut name = JOB_NAME_PREFIX.to_owned();
    for byte in random {
        write!(name, "{byte:02x}").expect("a string takes any text written to it");
    }
    let descriptor = UserOnlyDescriptor::new()?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>())
            .expect("the attributes' size fits a u32"),
        lpSecurityDescriptor: descriptor.as_raw(),
        bInheritHandle: FALSE,
    };
    let mut wide_name = wide_text(OsStr::new(&name))?;
    wide_name.push(0);
    // SAFETY: the call takes nothing and sets the thread's last error, which the creation below
    // leaves alone for a new job.
    unsafe { SetLastError(0) };
    // SAFETY: the attributes and the name are live past the call, which answers a new handle or
    // null.
    let raw_job = unsafe { CreateJobObjectW(&raw const attributes, wide_name.as_ptr()) };
    // SAFETY: the call takes nothing and reads the thread's last error, set by the creation.
    let created_error = unsafe { GetLastError() };
    if raw_job.is_null() {
        return Err(io::Error::from_raw_os_error(
            i32::try_from(created_error).unwrap_or(i32::MAX),
        ));
    }
    // SAFETY: the handle was just opened and is owned by nothing else.
    let job = unsafe { OwnedHandle::from_raw_handle(raw_job) };
    if created_error == ERROR_ALREADY_EXISTS {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "a job of the drawn name already exists",
        ));
    }
    if matches!(policy, ParentJobPolicy::BreakAway) {
        set_job_limits(job.as_handle(), JOB_OBJECT_LIMIT_BREAKAWAY_OK)?;
    }
    Ok((job, name))
}

/// Waits for `process` to exit on the system's thread pool, then reads its exit code. Fails with
/// the system's error from the wait's registration or the code's read.
pub(crate) async fn wait_for_exit(process: Arc<OwnedHandle>) -> io::Result<ExitStatus> {
    let exit_wait = HandleWait::new(Arc::clone(&process))?;
    exit_wait.notified().await;
    drop(exit_wait);
    Ok(ExitStatus::from_raw(read_exit_code(process.as_handle())?))
}
