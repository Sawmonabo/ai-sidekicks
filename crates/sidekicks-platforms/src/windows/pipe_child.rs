//! A pipe child's start on Windows: two named pipes, the parent's ends overlapped servers tokio
//! drives and the child's ends non-overlapped inheritable clients, started by `CreateProcessW`
//! with a handle list naming only those two and its standard handles, in a job killed on close.

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io;
use std::os::windows::io::{AsHandle as _, AsRawHandle as _, OwnedHandle};
use std::process::ExitStatus;
use std::sync::Arc;

use futures_util::FutureExt as _;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::System::JobObjects::{
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST, ResumeThread,
};

use crate::lasting_child::LastingCommand;
use crate::pipe_child::PipeChild;
use crate::windows::lasting_child::wait_for_exit;
use crate::windows::null_device::NULL_DEVICE_PATH;
use crate::windows::private_pipe::create_private_pipe;
use crate::windows::process_containment::create_kill_on_close_job;
use crate::windows::process_start::attributes::AttributeList;
use crate::windows::process_start::environment::compose_environment_block;
use crate::windows::process_start::handles::duplicate_inheritable;
use crate::windows::process_start::launch::{
    LaunchedProcess, ProcessLaunch, compose_checked_command_line, launch_extended_process,
};
use crate::windows::wide_text::wide_text;

// The start of the names of the pipe the child reads and the one it writes; the daemon's id and
// random bytes follow.
const IN_PIPE_NAME_PREFIX: &str = r"\\.\pipe\ai-sidekicks-pipe-child-in-";
const OUT_PIPE_NAME_PREFIX: &str = r"\\.\pipe\ai-sidekicks-pipe-child-out-";

/// A started pipe child, its whole tree ended when this drops, since its job is killed on close.
#[derive(Debug)]
pub struct PipeChildProcess {
    process: Arc<OwnedHandle>,
    _job: OwnedHandle,
    id: u32,
}

impl PipeChildProcess {
    /// The child's process id.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Waits for the child's exit and answers how it ended. Fails with the system's error from the
    /// wait or the exit code's read.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        wait_for_exit(Arc::clone(&self.process)).await
    }
}

/// Starts `command` with its standard input and output the null device, inheriting only those, its
/// error output and the read end and write end of two named pipes, whose handle values it appends
/// as `--remote-debugging-io-pipes=<read>,<write>`, in a job of its own killed on close, and
/// answers the parent's halves of both pipes and the child. Runs on the daemon's spawner thread,
/// which has the runtime entered, so no other start inherits the two handles meanwhile. The
/// parent's copies of the child's ends close when this returns, whether the start succeeded or
/// not. Fails with the system's error from the pipes, the job or the start.
pub fn start_pipe_child(command: LastingCommand) -> io::Result<PipeChild> {
    Ok(start(command, Protocol::DevTools)?.0)
}

/// A WSL command held in a kill-on-close job until the launch is approved.
/// Dropping this before resume ends the child without running user code.
pub(crate) struct SuspendedWsl {
    child: PipeChild,
    thread: OwnedHandle,
}

impl SuspendedWsl {
    /// Runs the already prepared command, failing if the system cannot resume it.
    pub(crate) fn resume(self) -> io::Result<PipeChild> {
        // SAFETY: the thread is the primary thread of the suspended process inside our job.
        match unsafe { ResumeThread(self.thread.as_raw_handle()) } {
            1 => Ok(self.child),
            u32::MAX => Err(io::Error::last_os_error()),
            _ => Err(io::Error::other("WSL had an unexpected suspension count")),
        }
    }
}

/// Prepares WSL with private standard streams and a kill-on-close job.
/// Interop programs it starts belong to the person and may outlive the channel.
pub(crate) fn prepare_wsl(command: LastingCommand) -> io::Result<SuspendedWsl> {
    let (child, thread) = start(command, Protocol::Wsl)?;
    Ok(SuspendedWsl { child, thread })
}

#[derive(Clone, Copy)]
enum Protocol {
    DevTools,
    Wsl,
}

fn start(command: LastingCommand, protocol: Protocol) -> io::Result<(PipeChild, OwnedHandle)> {
    let (writer, child_reader_end) = create_pipe(Direction::ToChild)?;
    let (reader, child_writer_end) = create_pipe(Direction::FromChild)?;
    let child_reader = duplicate_inheritable(child_reader_end.as_handle())?;
    let child_writer = duplicate_inheritable(child_writer_end.as_handle())?;
    drop(child_reader_end);
    drop(child_writer_end);
    let null_device = OpenOptions::new()
        .read(true)
        .write(true)
        .open(NULL_DEVICE_PATH)?;
    let standard_stream = duplicate_inheritable(null_device.as_handle())?;
    let error_output = duplicate_inheritable(command.error_output.as_handle())?;
    drop(command.error_output);

    // A handle's value is what Chromium reads back as an unsigned integer.
    let pipe_argument = match protocol {
        Protocol::DevTools => Some(format!(
            "--remote-debugging-io-pipes={},{}",
            child_reader.as_raw_handle() as usize,
            child_writer.as_raw_handle() as usize
        )),
        Protocol::Wsl => None,
    };
    let mut program = wide_text(command.program.as_os_str())?;
    program.push(0);
    let mut command_line = compose_checked_command_line(
        command.program.as_os_str(),
        command
            .arguments
            .iter()
            .map(OsStr::new)
            .chain(pipe_argument.as_deref().map(OsStr::new)),
    )?;
    let environment = compose_environment_block(&command.environment)?;
    let mut working_folder = wide_text(command.working_folder.as_os_str())?;
    working_folder.push(0);

    let (streams, limits, flags) = match protocol {
        Protocol::DevTools => (
            [
                standard_stream.as_handle(),
                standard_stream.as_handle(),
                error_output.as_handle(),
            ],
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            CREATE_NO_WINDOW,
        ),
        Protocol::Wsl => (
            [
                child_reader.as_handle(),
                child_writer.as_handle(),
                error_output.as_handle(),
            ],
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
            CREATE_NO_WINDOW | CREATE_SUSPENDED,
        ),
    };
    let job = create_kill_on_close_job(limits)?;
    let jobs = [job.as_handle()];
    let inherited = [
        standard_stream.as_handle(),
        error_output.as_handle(),
        child_reader.as_handle(),
        child_writer.as_handle(),
    ];
    let mut attributes = AttributeList::new(2)?;
    attributes.update(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;
    attributes.update(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &inherited)?;
    // SAFETY: the start supplies no raw security attributes.
    let launched = unsafe {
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
            Some(streams),
        )
    };
    drop(attributes);
    drop(child_reader);
    drop(child_writer);
    let LaunchedProcess {
        process,
        thread,
        id,
    } = launched?;
    let child = PipeChild {
        process: PipeChildProcess {
            process: Arc::new(process),
            _job: job,
            id,
        },
        writer,
        reader,
    };
    Ok((child, thread))
}

// Which way a pipe carries bytes.
#[derive(Clone, Copy)]
enum Direction {
    ToChild,
    FromChild,
}

// A new named pipe open only to this user and this machine: the parent's overlapped server, and
// the child's synchronous client, already connected.
fn create_pipe(direction: Direction) -> io::Result<(NamedPipeServer, OwnedHandle)> {
    let prefix = match direction {
        Direction::ToChild => IN_PIPE_NAME_PREFIX,
        Direction::FromChild => OUT_PIPE_NAME_PREFIX,
    };
    let is_to_child = matches!(direction, Direction::ToChild);
    let (server, name) = create_private_pipe(
        prefix,
        ServerOptions::new()
            .access_inbound(!is_to_child)
            .access_outbound(is_to_child),
    )?;
    // `std` opens with no overlapped flag, so the child reads and writes it synchronously.
    let client = OpenOptions::new()
        .read(is_to_child)
        .write(!is_to_child)
        .open(&name)?;
    // The client is connected, so the server's connect answers at its first poll.
    server
        .connect()
        .now_or_never()
        .ok_or_else(|| io::Error::other("the pipe child's pipe did not connect"))??;
    Ok((server, OwnedHandle::from(client)))
}
