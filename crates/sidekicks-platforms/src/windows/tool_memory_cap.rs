//! A private job around the command and its descendants. The launcher gets assignment rights.
//! The service owns the completion port so a detached child remains covered after wrapper exit.

use std::ffi::OsStr;
use std::io;
use std::os::windows::io::{
    AsHandle as _, AsRawHandle as _, BorrowedHandle, FromRawHandle as _, OwnedHandle,
};
use std::process::Command;
use std::ptr;
use std::sync::Arc;

use tokio::sync::oneshot;
use windows_sys::Win32::Foundation::{FALSE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::IO::{
    CreateIoCompletionPort, GetQueuedCompletionStatus, PostQueuedCompletionStatus,
};
use windows_sys::Win32::System::JobObjects::{
    JOB_OBJECT_LIMIT_JOB_MEMORY, JOBOBJECT_ASSOCIATE_COMPLETION_PORT,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectAssociateCompletionPortInformation,
    OpenJobObjectW, SetInformationJobObject,
};
use windows_sys::Win32::System::SystemServices::{
    JOB_OBJECT_ASSIGN_PROCESS, JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO, JOB_OBJECT_MSG_JOB_MEMORY_LIMIT,
};
use windows_sys::Win32::System::Threading::INFINITE;

use super::command_wrapper::launch;
use super::known_folder::system_folder;
use super::pinned_process::{PinnedProcess, current_process, end_job_processes};
use super::process_containment::{apply_job_limits, create_named_job, job_has_active_processes};
use super::process_user::{ProcessUser, UserOnlyDescriptor, restricting_sid, sid_text};
use super::wide_text::wide_text;
use crate::{Spawner, ToolMemoryCap};

const WRAPPER_ENDED: usize = 1;
const STOP_WATCH: usize = 2;

struct MemoryJob {
    handle: OwnedHandle,
    port: Arc<OwnedHandle>,
    name: String,
}

// If the start fails or the wait is canceled, wake the native thread before dropping the port.
struct Watch(Arc<OwnedHandle>);

impl Drop for Watch {
    fn drop(&mut self) {
        if let Err(error) = post(&self.0, STOP_WATCH) {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the tool memory watch could not be stopped"
            );
        }
    }
}

/// Checks actual nested job assignment, including the restrictions of the service's parent job.
pub(crate) async fn probe_memory_cap(spawner: &Spawner) -> io::Result<()> {
    spawner
        .run(|| {
            let job = MemoryJob::new(current_process(), 64 * 1024 * 1024)?;
            let mut command = Command::new(system_folder().join("cmd.exe"));
            command.args(["/d", "/c", "exit", "0"]);
            // The launch leaves the child suspended. Dropping its inner job ends it without a run.
            drop(launch::start(&command, None, None, Some(&job.name))?);
            Ok(())
        })
        .await?
}

/// Sets the hard commit limit and attaches the port while the job is empty. Assignment is part
/// of process creation, so even a command that forks immediately is held.
pub(crate) async fn limit_command(wrapper: PinnedProcess, bytes: u64) -> io::Result<ToolMemoryCap> {
    let job = tokio::task::spawn_blocking(move || {
        let job = MemoryJob::new(wrapper.handle(), bytes)?;
        Ok::<_, io::Error>((wrapper, job))
    })
    .await??;
    let (wrapper, job) = job;
    let group = Some(job.name.clone());
    let watch = Watch(Arc::clone(&job.port));
    let (answer, mut result) = oneshot::channel();
    std::thread::Builder::new()
        .name("tool memory cap".to_owned())
        .spawn(move || drop(answer.send(job.wait())))?;
    let stopped = Box::pin(async move {
        let answer = tokio::select! {
            result = &mut result => result,
            ended = wrapper.wait_for_end() => {
                ended?;
                // A failed launch never added a process, so the job sends no empty notification.
                post(&watch.0, WRAPPER_ENDED)?;
                result.await
            }
        };
        drop(watch);
        answer.map_err(io::Error::other)?
    });
    Ok(ToolMemoryCap { group, stopped })
}

/// Opens the job for assignment only. No child inherits this handle.
pub(crate) fn open_memory_job(name: &str) -> io::Result<OwnedHandle> {
    let mut name = wide_text(OsStr::new(name))?;
    name.push(0);
    // SAFETY: the name is terminated and lives through the call.
    let handle = unsafe { OpenJobObjectW(JOB_OBJECT_ASSIGN_PROCESS, FALSE, name.as_ptr()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful open returned a new handle owned by this call.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

impl MemoryJob {
    fn new(wrapper: BorrowedHandle<'_>, bytes: u64) -> io::Result<Self> {
        let user = ProcessUser::of_process(wrapper)?;
        let sid = sid_text(user.sid())?;
        // Restricted tokens check both the user and restricted SID lists. The low integrity
        // label lets sandboxed launchers assign the child. Only the service can set limits.
        let restricted = restricting_sid(wrapper)?
            .map_or_else(String::new, |group| format!("(A;;0x1;;;{group})"));
        let descriptor = UserOnlyDescriptor::from_sddl(&format!(
            "D:P(A;;0x1;;;{sid}){restricted}(A;;RC;;;OW)S:(ML;;NW;;;LW)"
        ))?;
        let (handle, name) = create_named_job("ai-sidekicks-tool-", &descriptor)?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
            JobMemoryLimit: usize::try_from(bytes).map_err(io::Error::other)?,
            ..Default::default()
        };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_JOB_MEMORY;
        apply_job_limits(handle.as_handle(), &limits)?;
        // SAFETY: a null existing port and INVALID_HANDLE_VALUE request a new completion port.
        let port = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, ptr::null_mut(), 0, 1) };
        if port.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: this is the newly allocated completion port, now owned here alone.
        let port = Arc::new(unsafe { OwnedHandle::from_raw_handle(port) });
        let association = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
            CompletionKey: ptr::null_mut(),
            CompletionPort: port.as_raw_handle(),
        };
        // SAFETY: both handles and the complete association record live through the call.
        let attached = unsafe {
            SetInformationJobObject(
                handle.as_raw_handle(),
                JobObjectAssociateCompletionPortInformation,
                (&raw const association).cast(),
                u32::try_from(size_of_val(&association)).expect("association fits u32"),
            )
        };
        if attached == FALSE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle, port, name })
    }

    fn wait(self) -> io::Result<bool> {
        loop {
            let mut message = 0;
            let mut key = 0;
            let mut process = ptr::null_mut();
            // SAFETY: this job owns the port. The returned process id is never dereferenced.
            let received = unsafe {
                GetQueuedCompletionStatus(
                    self.port.as_raw_handle(),
                    &raw mut message,
                    &raw mut key,
                    &raw mut process,
                    INFINITE,
                )
            };
            if received == FALSE {
                return Err(io::Error::last_os_error());
            }
            match (key, message) {
                (0, JOB_OBJECT_MSG_JOB_MEMORY_LIMIT) => {
                    // Windows denies the allocation but leaves the process running.
                    end_job_processes(&self.handle)?;
                    return Ok(true);
                }
                (0, JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO) | (STOP_WATCH, _) => return Ok(false),
                (WRAPPER_ENDED, _) if !job_has_active_processes(self.handle.as_handle())? => {
                    return Ok(false);
                }
                _ => {}
            }
        }
    }
}

fn post(port: &OwnedHandle, key: usize) -> io::Result<()> {
    // SAFETY: the caller holds the port and no data pointer accompanies this wake.
    if unsafe { PostQueuedCompletionStatus(port.as_raw_handle(), 0, key, ptr::null()) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
