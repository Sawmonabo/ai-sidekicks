//! The daemon's hold on what it starts, on Windows: a job the daemon assigns itself to at start.
//! Every process the daemon or its children start joins it, the `ConPTY` shells alacritty starts
//! with no hook among them, and the job ends every one of them when its last handle closes, which
//! the daemon's own end closes, a crash included. A child that asks to leave it may, which a
//! lasting child does; so that nothing a shell runs can leave with it, each shell's `shell` mode
//! also runs in a job of its own, nested in the daemon's, which allows no leaving and ends the
//! shell's whole tree once the shell's hold drops. Where an outer job the daemon was started in
//! refuses a nested job, the daemon runs without either, which its start logs once.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::{self, ErrorKind};
use std::os::windows::io::{
    AsHandle as _, AsRawHandle as _, BorrowedHandle, FromRawHandle as _, OwnedHandle,
};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, Weak};

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_MORE_DATA, FALSE, GetLastError, SetLastError,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
};

use crate::process::tree::tree_order;
use crate::windows::error_codes::win32_code;
use crate::windows::pinned_process::{is_process_in_job, open_process};
use crate::windows::process_user::UserOnlyDescriptor;
use crate::windows::wide_text::wide_text;
use crate::{ParentProcess, PinnedProcess, pin_running_process, read_parent_process};

/// Random bytes in a job name, encoded as lowercase hex.
pub(crate) const JOB_NAME_RANDOM_BYTES: usize = 16;

/// The daemon's job, held open for the daemon's whole life; its handle closes only with the
/// process. Unset where an outer job refused it.
static DAEMON_JOB: OnceLock<OwnedHandle> = OnceLock::new();

/// Whether the daemon actually holds its kill-on-close job. Only short children
/// launched without breakaway inherit this guarantee.
pub fn short_children_end_with_daemon() -> bool {
    DAEMON_JOB.get().is_some()
}

// The shell owns its handle. The lock keeps its final close ordered after membership reads.
static SHELL_JOBS: LazyLock<Mutex<HashMap<u32, Weak<OwnedHandle>>>> = LazyLock::new(Mutex::default);

/// One shell's own job, which ends the shell's whole tree as its handle closes.
pub(crate) struct ShellJob {
    root: u32,
    job: Arc<OwnedHandle>,
}

/// Makes a nameless job that ends every process in it once its last handle closes and lets a child
/// started with `CREATE_BREAKAWAY_FROM_JOB` leave it, and assigns the daemon's own process to it;
/// a job the daemon already runs in becomes the new one's parent, and one that refuses a nested
/// job leaves the daemon without its job, logged. Fails with `AlreadyExists` once the job is made,
/// else with the system's error.
pub(crate) fn contain_daemon_descendants() -> io::Result<()> {
    // A second job would end the daemon with it once its handle dropped.
    if DAEMON_JOB.get().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "the daemon's job was already made",
        ));
    }
    let job = create_kill_on_close_job(
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    )?;
    // SAFETY: the job is open, and the current process's pseudo handle needs no closing.
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) } == FALSE {
        let error = io::Error::last_os_error();
        // An outer job with limits a nested job may not carry refuses the assignment.
        if win32_code(&error) == Some(ERROR_ACCESS_DENIED) {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "an outer job refuses the service's own, so what the service starts is not ended \
                 with it"
            );
            return Ok(());
        }
        return Err(error);
    }
    // Only the start calls this, once, so the cell is empty; a lost race would leave the job's
    // handle in the losing value, which the process then keeps by leaking it.
    if let Err(job) = DAEMON_JOB.set(job) {
        std::mem::forget(job);
    }
    Ok(())
}

/// Puts the just-started `shell` mode `pid` in a job of its own, nested in the daemon's, that lets
/// nothing leave it and ends every process in it once its handle closes; `None` where the daemon
/// runs without its job. Fails with the system's error.
pub(crate) fn contain_shell(pid: u32) -> io::Result<Option<ShellJob>> {
    if DAEMON_JOB.get().is_none() {
        return Ok(None);
    }
    hold_in_own_job(pid).map(Some)
}

// Makes a job that ends every process in it once its handle closes, letting none leave, and
// assigns process `pid` to it.
fn hold_in_own_job(pid: u32) -> io::Result<ShellJob> {
    let job = Arc::new(create_kill_on_close_job(
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    )?);
    assign_to_job(job.as_handle(), pid)?;
    shell_jobs().insert(pid, Arc::downgrade(&job));
    Ok(ShellJob { root: pid, job })
}

fn assign_to_job(job: BorrowedHandle<'_>, pid: u32) -> io::Result<()> {
    let process = open_process(pid, PROCESS_SET_QUOTA | PROCESS_TERMINATE)?;
    // SAFETY: both handles are open, the process's with the rights an assignment needs.
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn shell_jobs() -> MutexGuard<'static, HashMap<u32, Weak<OwnedHandle>>> {
    SHELL_JOBS
        .lock()
        .expect("a panic holding the shell jobs ends the service")
}

impl Drop for ShellJob {
    fn drop(&mut self) {
        let mut jobs = shell_jobs();
        if jobs
            .get(&self.root)
            .is_some_and(|job| std::ptr::eq(job.as_ptr(), Arc::as_ptr(&self.job)))
        {
            jobs.remove(&self.root);
        }
    }
}

/// Pins the other members of the shell's job, or returns `None` if the shell has no job.
/// Fails when the job or a member cannot be read.
pub(crate) fn pin_shell_job(root: &PinnedProcess) -> io::Result<Option<Vec<(PinnedProcess, u32)>>> {
    let jobs = shell_jobs();
    let Some(job) = jobs.get(&root.id()).and_then(Weak::upgrade) else {
        return Ok(None);
    };
    if !is_process_in_job(root.handle(), Some(job.as_handle()))? {
        // A reused id cannot lend another shell's job to this root.
        return Ok(Some(Vec::new()));
    }
    let mut members = HashMap::new();
    for id in job_process_ids(job.as_handle())? {
        if id != root.id()
            && let Some(process) = pin_running_process(id)?
            && is_process_in_job(process.handle(), Some(job.as_handle()))?
        {
            members.insert(id, process);
        }
    }
    drop(job);
    drop(jobs);
    // A detached member still belongs to this shell, even when its immediate parent is gone.
    let mut parents = HashMap::new();
    for (&id, process) in &members {
        let parent = match read_parent_process(process)? {
            ParentProcess::Pinned(parent) if members.contains_key(&parent.id()) => parent.id(),
            ParentProcess::Pinned(_) | ParentProcess::Root | ParentProcess::Ended => root.id(),
        };
        parents.insert(id, parent);
    }
    let order = tree_order(root.id(), parents.iter().map(|(&id, &parent)| (parent, id)));
    Ok(Some(
        order
            .into_iter()
            .skip(1)
            .map(|id| {
                let member = members
                    .remove(&id)
                    .expect("each job member is visited once");
                (member, parents[&id])
            })
            .collect(),
    ))
}

fn job_process_ids(job: BorrowedHandle<'_>) -> io::Result<Vec<u32>> {
    const HEADER: usize =
        std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList) / size_of::<usize>();
    let mut capacity = 16;
    loop {
        let units = HEADER + capacity;
        let length = u32::try_from(units * size_of::<usize>()).map_err(io::Error::other)?;
        let mut buffer = vec![0_usize; units];
        let list = buffer
            .as_mut_ptr()
            .cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
        // SAFETY: The job is live. A usize array provides the alignment of the header and the
        // variable number of process ids. The byte count covers only this allocation.
        if unsafe {
            QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectBasicProcessIdList,
                list.cast(),
                length,
                std::ptr::null_mut(),
            )
        } == FALSE
        {
            let error = io::Error::last_os_error();
            if win32_code(&error) == Some(ERROR_MORE_DATA) {
                capacity *= 2;
                continue;
            }
            return Err(error);
        }
        // SAFETY: A successful call wrote the complete header into the aligned buffer.
        let header = unsafe { &*list };
        if header.NumberOfAssignedProcesses > header.NumberOfProcessIdsInList {
            capacity *= 2;
            continue;
        }
        let count = usize::try_from(header.NumberOfProcessIdsInList).map_err(io::Error::other)?;
        return buffer[HEADER..HEADER + count]
            .iter()
            .map(|&id| u32::try_from(id).map_err(io::Error::other))
            .collect();
    }
}

/// Whether the job still has a running member. Fails with the system's error.
pub(crate) fn job_has_active_processes(job: BorrowedHandle<'_>) -> io::Result<bool> {
    let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    let size = u32::try_from(size_of_val(&accounting)).expect("the job record fits a u32");
    // SAFETY: The handle is live and the query writes only the specified record.
    if unsafe {
        QueryInformationJobObject(
            job.as_raw_handle(),
            JobObjectBasicAccountingInformation,
            (&raw mut accounting).cast(),
            size,
            std::ptr::null_mut(),
        )
    } == FALSE
    {
        return Err(io::Error::last_os_error());
    }
    Ok(accounting.ActiveProcesses != 0)
}

/// Makes a job under a fresh name with the given access list. Fails on a name collision.
pub(crate) fn create_named_job(
    prefix: &str,
    descriptor: &UserOnlyDescriptor,
) -> io::Result<(OwnedHandle, String)> {
    let mut random = [0_u8; JOB_NAME_RANDOM_BYTES];
    getrandom::fill(&mut random).map_err(io::Error::other)?;
    let mut name = prefix.to_owned();
    for byte in random {
        write!(name, "{byte:02x}").expect("a string takes any text written to it");
    }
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
    Ok((job, name))
}

/// Makes a nameless job with `limit_flags`, which name its kill on close. Fails with the
/// system's error.
pub(crate) fn create_kill_on_close_job(limit_flags: JOB_OBJECT_LIMIT) -> io::Result<OwnedHandle> {
    // SAFETY: both arguments may be null, for default security and no name; the call answers a new
    // handle or null.
    let raw_job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if raw_job.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle was just opened and is owned by nothing else.
    let job = unsafe { OwnedHandle::from_raw_handle(raw_job) };
    set_job_limits(job.as_handle(), limit_flags)?;
    Ok(job)
}

/// Sets `job`'s limits to `limit_flags` alone, every other limit cleared. Fails with the system's
/// error.
pub(crate) fn set_job_limits(
    job: BorrowedHandle<'_>,
    limit_flags: JOB_OBJECT_LIMIT,
) -> io::Result<()> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = limit_flags;
    apply_job_limits(job, &limits)
}

/// Installs the job's full limit record. Fails with the system's error.
pub(crate) fn apply_job_limits(
    job: BorrowedHandle<'_>,
    limits: &JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
) -> io::Result<()> {
    let length = u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
        .expect("the limits' size fits a u32");
    // SAFETY: the job is open, and the call reads `length` bytes of the live limits.
    let is_set = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(limits).cast(),
            length,
        )
    };
    if is_set == FALSE {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::os::windows::io::AsHandle as _;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    use super::{assign_to_job, contain_daemon_descendants, hold_in_own_job};
    use crate::test_program::this_test_program;
    use crate::{pin_child_process, process_table};

    /// The daemon's stand-in's test.
    const DAEMON_STAND_IN: &str =
        "windows::process_containment::tests::the_daemon_stand_in_starts_a_child_in_its_job";

    /// What the stand-in prints before the id of the child it started.
    const CHILD_LINE_START: &str = "started child ";

    /// How long a test waits for its child to end once the job holding it has ended.
    const CHILD_END_WAIT_MILLISECONDS: u32 = 10_000;

    #[test]
    #[ignore = "run only as the job test's child"]
    fn the_daemon_stand_in_starts_a_child_in_its_job() {
        contain_daemon_descendants().expect("the daemon's job is made");
        let second = contain_daemon_descendants().expect_err("a second job is refused");
        assert_eq!(second.kind(), std::io::ErrorKind::AlreadyExists);
        #[expect(
            clippy::zombie_processes,
            reason = "the stand-in ends with its child running, which the daemon's job then ends"
        )]
        let child = Command::new("ping")
            .args(["-n", "120", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the child starts");
        writeln!(std::io::stdout(), "{CHILD_LINE_START}{}", child.id())
            .expect("the child's id is written");
    }

    #[test]
    fn a_child_the_daemon_started_ends_with_the_daemon() {
        let output = this_test_program(DAEMON_STAND_IN)
            .stdin(Stdio::null())
            .output()
            .expect("the stand-in runs");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        let child_id: u32 = stdout
            .lines()
            .find_map(|line| line.strip_prefix(CHILD_LINE_START))
            .expect("the stand-in names its child")
            .trim()
            .parse()
            .expect("the child's id is a number");

        // SAFETY: the call takes an access mask, a flag and an id, and answers a handle or null.
        let child = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, child_id) };
        if child.is_null() {
            // The child is gone already, its id no longer naming a process.
            return;
        }
        // SAFETY: the handle was just opened with the right to wait on it.
        let waited = unsafe { WaitForSingleObject(child, CHILD_END_WAIT_MILLISECONDS) };
        // SAFETY: the handle is open and owned here alone.
        unsafe { CloseHandle(child) };
        assert_eq!(waited, WAIT_OBJECT_0, "the child outlived the daemon's job");
    }

    // A member with no live parent in the job must still be discoverable under the shell.
    #[test]
    fn a_shell_s_own_job_ends_its_process_as_the_hold_drops() {
        let mut command = Command::new("ping");
        command
            .args(["-n", "120", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = command.spawn().expect("the child starts");
        let job = hold_in_own_job(child.id()).expect("the child is held in a job of its own");
        let mut detached = command.spawn().expect("the detached member starts");
        assign_to_job(job.job.as_handle(), detached.id()).expect("the member joins the job");
        let root = pin_child_process(child.id()).expect("the child is pinned");
        let mut members = root.pin_descendants(&process_table());
        assert_eq!(members.len(), 1);
        let (member, parent) = members.pop().expect("one member").expect("the member pins");
        assert_eq!((member.id(), parent), (detached.id(), child.id()));
        drop(job);
        let bound = Duration::from_millis(u64::from(CHILD_END_WAIT_MILLISECONDS));
        assert!(root.wait_for_exit(bound).expect("the shell exit reads"));
        assert!(member.wait_for_exit(bound).expect("the member exit reads"));
        child.wait().expect("the child is reaped");
        detached.wait().expect("the detached member is reaped");
    }
}
