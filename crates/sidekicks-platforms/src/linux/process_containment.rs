//! The daemon's hold on what it starts, on Linux: a child subreaper that no other process of the
//! account may read and that reaps each orphan it takes in as the orphan ends, and, where systemd
//! delegated the daemon's own cgroup to it, a cgroup of its own for each shell inside that one,
//! ended whole. systemd marks a delegated cgroup with the
//! `trusted.delegate` or `user.delegate` attribute and forbids making cgroups below any other it
//! manages, so the daemon makes none without the mark; it first moves itself into the leaf `daemon`
//! inside its cgroup, since a cgroup with processes of its own holds no cgroup a controller
//! reaches, then puts each shell in a cgroup named for its daemon instance and process id beside
//! that leaf, so stopping the daemon's unit still reaches every shell. Without the mark, in the
//! root cgroup, or with no unified hierarchy mounted (as read from `/proc/self/mountinfo`), no
//! cgroup is made. The start logs this once, and the orphan sweep's search by nonce still finds
//! what a crash leaves. A shell's cgroup
//! is ended through `cgroup.kill`, which kills every process in it, one that forks meanwhile
//! included, or on a kernel before 5.14, which has no such file, by killing each process it lists
//! until none is left. The start's sweep accepts only shell names this instance generates.

use std::collections::HashSet;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::fcntl::{OFlag, openat};
use nix::sys::prctl::{set_child_subreaper, set_dumpable};
use nix::sys::stat::Mode;
use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
use sha2::{Digest as _, Sha256};
use tokio::signal::unix::{SignalKind, signal};

use crate::linux::mount_info::{MOUNT_INFO_PATH, MountEntry, mount_entries};
use crate::linux::{is_children_listed, read_thread_children};
use crate::posix::process::id::system_process_id;
use crate::regular_file_open::check_stays_beneath;
use crate::{
    DaemonInstance, PinnedProcess, Spawner, entry_identity, open_file_identity, pin_running_process,
};

// The cgroups this process runs in, one line per hierarchy.
const OWN_CGROUP_PATH: &str = "/proc/self/cgroup";

// The file system type of the unified cgroup hierarchy.
const UNIFIED_FILE_SYSTEM: &str = "cgroup2";

// The line of a process's cgroup file that names its place in the unified hierarchy.
const UNIFIED_CGROUP_PREFIX: &str = "0::";

// The attributes systemd marks a delegated cgroup with: the trusted one where systemd runs as
// root, the user one where a user's manager does.
const DELEGATE_MARKS: [&CStr; 2] = [c"trusted.delegate", c"user.delegate"];

// The leaf the daemon moves itself into inside its delegated cgroup.
const DAEMON_LEAF_NAME: &str = "daemon";

// The account's shell cgroup prefix; each isolated instance has its own longer prefix.
const SHELL_CGROUP_PREFIX: &str = "shell-";

// A cgroup's files: the processes in it, the switch that kills them all, and its events.
const PROCESSES_FILE: &str = "cgroup.procs";
const KILL_FILE: &str = "cgroup.kill";
const EVENTS_FILE: &str = "cgroup.events";

// How long ending a shell's cgroup waits for its killed processes to be gone.
const CGROUP_END_BOUND: Duration = Duration::from_secs(5);

/// The daemon's delegated cgroup and the prefix of its own shell cgroups; unset where the daemon
/// took no cgroup.
static SHELL_CGROUPS: OnceLock<ShellCgroups> = OnceLock::new();

struct ShellCgroups {
    parent: PathBuf,
    name_prefix: String,
}

/// One shell's cgroup, ended and removed as it drops: off the runtime's workers, through its
/// blocking pool, when dropped inside the runtime, and in place otherwise.
pub(crate) struct ShellCgroup {
    folder: PathBuf,
    // The name can belong to another shell by the time the blocking pool runs the cleanup.
    directory: Arc<File>,
}

/// Makes this process a child subreaper, so an orphan below it becomes its child rather than
/// init's. Fails with the system's error.
pub(crate) fn take_in_orphans() -> io::Result<()> {
    Ok(set_child_subreaper(true)?)
}

/// Makes the daemon a child subreaper, so an orphan below it is its child rather than init's and
/// the start confirmation's writer check, not the parent check alone, refuses a `shell` mode whose
/// parent ended; marks it not dumpable, so another process of the account cannot read its memory;
/// and takes its delegated cgroup for the shells' cgroups, where it has one, logging why it has
/// none. Called once, at the start. Fails with the system's error from the first two.
pub(crate) fn contain_daemon_descendants(instance: &DaemonInstance) -> io::Result<()> {
    take_in_orphans()?;
    set_dumpable(false)?;
    let taken = fs::read_to_string(MOUNT_INFO_PATH)
        .and_then(|mount_info| Ok((mount_info, fs::read_to_string(OWN_CGROUP_PATH)?)))
        .and_then(|(mount_info, own_cgroup)| {
            take_delegated_cgroup(&mount_info, &own_cgroup, std::process::id())
        });
    match taken {
        Ok(Some(own)) => {
            SHELL_CGROUPS.get_or_init(|| ShellCgroups::new(own, instance));
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "the daemon's cgroup could not be taken, so no shell gets a cgroup of its own"
        ),
    }
    Ok(())
}

/// Reaps each orphan this process took in as it ends: a pass at once, then one at each `SIGCHLD`,
/// on a task of the runtime that holds `spawner`, so the spawner's thread, whose children the
/// kernel would hand to the main thread once it ended, lives while the reap runs. Reaps nothing,
/// logged, where the kernel lists no thread's children. Must be called within the runtime. Fails
/// with the system's error when the signal cannot be watched.
pub(crate) fn reap_taken_in_orphans(spawner: Spawner) -> io::Result<()> {
    if !is_children_listed()? {
        tracing::warn!(
            "the kernel lists no thread's children, so the orphans the daemon takes in are not \
             reaped"
        );
        return Ok(());
    }
    // Watched before the first pass, so an orphan that ends during it still wakes the next one.
    let mut child_changes = signal(SignalKind::child())?;
    tokio::spawn(async move {
        let _spawner = spawner;
        loop {
            if let Err(error) = reap_ended_orphans(None) {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the orphans the daemon took in could not be reaped"
                );
            }
            if child_changes.recv().await.is_none() {
                return;
            }
        }
    });
    Ok(())
}

/// The orphans this process took in as a child subreaper: the children listed under its main
/// thread, to which the kernel hands every orphan while that thread runs, and on which the daemon
/// starts no child of its own, since each starts on the spawner's thread; the command wrapper
/// starts its command there too. Fails with the read's error.
pub(crate) fn list_taken_in_orphans() -> io::Result<Vec<u32>> {
    let own_id = std::process::id();
    Ok(read_thread_children(own_id, own_id)?.unwrap_or_default())
}

/// Moves the shell into a fresh cgroup for this instance and `pid`, ending any leftover first,
/// or returns `None` without delegation. On failure, tries to remove a group opened but not
/// joined and returns the system's error.
pub(crate) fn contain_shell(pid: u32) -> io::Result<Option<ShellCgroup>> {
    let Some(cgroups) = SHELL_CGROUPS.get() else {
        return Ok(None);
    };
    move_into_shell_cgroup(cgroups.shell_path(pid), pid).map(Some)
}

/// Ends every shell cgroup a previous run of this instance left, killing what still runs in one;
/// nothing where the daemon took no cgroup. Blocking; a failure is logged.
pub(crate) fn end_leftover_shell_cgroups() {
    if let Some(cgroups) = SHELL_CGROUPS.get() {
        end_leftover_shell_cgroups_in(cgroups);
    }
}

impl ShellCgroups {
    fn new(parent: PathBuf, instance: &DaemonInstance) -> Self {
        let name_prefix = match instance {
            DaemonInstance::Account => SHELL_CGROUP_PREFIX.to_owned(),
            DaemonInstance::Isolated(home) => {
                let (path, identity) = home.path_and_identity();
                let mut hash = Sha256::new();
                hash.update(identity.volume.to_le_bytes());
                hash.update(identity.file.to_le_bytes());
                hash.update(path.as_os_str().as_bytes());
                let namespace = base16ct::lower::encode_string(&hash.finalize());
                format!("isolated-{namespace}-{SHELL_CGROUP_PREFIX}")
            }
        };
        Self {
            parent,
            name_prefix,
        }
    }

    fn shell_path(&self, pid: u32) -> PathBuf {
        self.parent.join(format!("{}{pid}", self.name_prefix))
    }

    // Round-trip the name to reject signs, padding and any suffix the daemon never writes.
    fn owns_shell_folder(&self, path: &Path) -> bool {
        path.file_name()
            .and_then(OsStr::to_str)
            .and_then(|name| name.strip_prefix(self.name_prefix.as_str()))
            .and_then(|suffix| suffix.parse::<u32>().ok())
            .is_some_and(|pid| system_process_id(pid).is_ok() && self.shell_path(pid) == path)
    }
}

impl Drop for ShellCgroup {
    fn drop(&mut self) {
        let folder = std::mem::take(&mut self.folder);
        let directory = Arc::clone(&self.directory);
        let end = move || end_open_cgroup(&folder, &directory);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(end)),
            Err(_outside_runtime) => end(),
        }
    }
}

/// Reaps every child the main thread lists that has ended other than `command`, a child the
/// caller waits on itself, passing again after any reap, since one `SIGCHLD` may stand for several
/// ends; the reads are of `/proc`, which never wait on a device. Each is reaped through a
/// descriptor pinned while the main thread still lists it, so a child the spawner started under an
/// id a reaped orphan left never has its exit taken. Fails with the read's or the wait's error, and
/// the next signal tries again.
pub(crate) fn reap_ended_orphans(command: Option<u32>) -> io::Result<()> {
    while reap_listed_ended_orphans(command)? > 0 {}
    Ok(())
}

// Reaps each child the main thread lists that has ended, `command` aside, without waiting;
// answers how many it reaped. Each is pinned, then reaped through its pin only while the main
// thread still lists it after the pin, so the pin names the orphan the first listing saw.
fn reap_listed_ended_orphans(command: Option<u32>) -> io::Result<usize> {
    let mut pinned: Vec<PinnedProcess> = Vec::new();
    for orphan in list_taken_in_orphans()? {
        if Some(orphan) != command
            && let Some(process) = pin_running_process(orphan)?
        {
            pinned.push(process);
        }
    }
    if pinned.is_empty() {
        return Ok(0);
    }
    let listed = list_taken_in_orphans()?;
    let mut reaped = 0;
    for orphan in pinned
        .iter()
        .filter(|process| listed.contains(&process.id()))
    {
        let status = loop {
            match waitid(
                Id::PIDFd(orphan.descriptor.as_fd()),
                WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG,
            ) {
                Ok(status) => break Some(status),
                // Already reaped, by a wait on the group it ran in.
                Err(Errno::ECHILD) => break None,
                Err(Errno::EINTR) => {}
                Err(errno) => return Err(errno.into()),
            }
        };
        if matches!(
            status,
            Some(WaitStatus::Exited(..) | WaitStatus::Signaled(..))
        ) {
            reaped += 1;
        }
    }
    Ok(reaped)
}

// The daemon's own cgroup, taken for the shells' cgroups: on the unified hierarchy, outside the
// root and marked delegated, with the daemon `daemon_pid` moved into its `daemon` leaf; `None`,
// logged, where it is none of those.
fn take_delegated_cgroup(
    mount_info: &str,
    own_cgroup: &str,
    daemon_pid: u32,
) -> io::Result<Option<PathBuf>> {
    let Some(mount) = unified_mount(mount_info) else {
        tracing::info!(
            "no unified cgroup hierarchy is mounted, so no shell gets a cgroup of its own"
        );
        return Ok(None);
    };
    let Some(own) = own_cgroup_folder(&mount, own_cgroup) else {
        tracing::info!(
            "the daemon runs in the root cgroup or none of the unified hierarchy, so no shell gets \
             a cgroup of its own"
        );
        return Ok(None);
    };
    if !is_delegated(&own)? {
        tracing::info!(
            cgroup = %own.display(),
            "the daemon's cgroup was not delegated to it, so no shell gets a cgroup of its own"
        );
        return Ok(None);
    }
    let leaf = own.join(DAEMON_LEAF_NAME);
    if let Err(error) = fs::create_dir(&leaf)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error);
    }
    join_cgroup(&open_cgroup(&leaf)?, daemon_pid)?;
    Ok(Some(own))
}

/// The first unified mount and the root it exposes.
pub(super) fn unified_mount(mount_info: &str) -> Option<MountEntry<'_>> {
    mount_entries(mount_info).find(|entry| entry.file_system_type == UNIFIED_FILE_SYSTEM)
}

/// Resolves the unified cgroup in a process's cgroup file, strictly beneath the mount root.
pub(super) fn own_cgroup_folder(mount: &MountEntry<'_>, own_cgroup: &str) -> Option<PathBuf> {
    let own = Path::new(
        own_cgroup
            .lines()
            .find_map(|line| line.strip_prefix(UNIFIED_CGROUP_PREFIX))?,
    );
    let relative = own.strip_prefix(&mount.root).ok()?;
    check_stays_beneath(relative).ok()?;
    (!relative.as_os_str().is_empty()).then(|| mount.mount_point.join(relative))
}

// Whether `folder` carries either delegation mark; a file system with no attributes carries none.
fn is_delegated(folder: &Path) -> io::Result<bool> {
    let path = CString::new(folder.as_os_str().as_bytes())?;
    for mark in DELEGATE_MARKS {
        // SAFETY: both names are live NUL-ended strings, and a null buffer of length 0 asks only
        // for the value's size.
        let size =
            unsafe { libc::lgetxattr(path.as_ptr(), mark.as_ptr(), std::ptr::null_mut(), 0) };
        if size >= 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ENODATA) => {}
            Some(libc::ENOTSUP) => return Ok(false),
            _ => return Err(error),
        }
    }
    Ok(false)
}

// Keep the same directory open across the control file reads and writes. Neither the group nor
// any of its controls may redirect the operation to another group.
fn open_cgroup(folder: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(folder)
}

fn open_control(directory: &File, name: &str, access: OFlag) -> io::Result<File> {
    let flags = access | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
    let mode = Mode::S_IRUSR | Mode::S_IWUSR;
    Ok(File::from(openat(directory, name, flags, mode)?))
}

fn join_cgroup(directory: &File, pid: u32) -> io::Result<()> {
    let access = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_TRUNC;
    open_control(directory, PROCESSES_FILE, access)?.write_all(pid.to_string().as_bytes())
}

// Makes the shell's cgroup, ending one a crash left first, and moves process `pid` into it.
fn move_into_shell_cgroup(folder: PathBuf, pid: u32) -> io::Result<ShellCgroup> {
    system_process_id(pid)?;
    if let Err(error) = fs::create_dir(&folder) {
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
        end_cgroup(&folder);
        fs::create_dir(&folder)?;
    }
    let directory = open_cgroup(&folder)?;
    if let Err(error) = join_cgroup(&directory, pid) {
        remove_cgroup(&folder, &directory);
        return Err(error);
    }
    Ok(ShellCgroup {
        folder,
        directory: Arc::new(directory),
    })
}

// Ends this instance's leftover shell cgroups. A failure is logged.
fn end_leftover_shell_cgroups_in(cgroups: &ShellCgroups) {
    let parent = &cgroups.parent;
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(
                cgroup = %parent.display(),
                error = &error as &(dyn std::error::Error + 'static),
                "the shells' cgroups a previous run left could not be listed"
            );
            return;
        }
    };
    for entry in entries {
        match entry {
            Ok(entry) => {
                let folder = entry.path();
                if cgroups.owns_shell_folder(&folder) {
                    end_cgroup(&folder);
                }
            }
            Err(error) => tracing::warn!(
                cgroup = %parent.display(),
                error = &error as &(dyn std::error::Error + 'static),
                "a cgroup a previous run left could not be read"
            ),
        }
    }
}

// A previous run left no open descriptor, so pin its group before touching any controls.
fn end_cgroup(folder: &Path) {
    match open_cgroup(folder) {
        Ok(directory) => end_open_cgroup(folder, &directory),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(
            folder = %folder.display(),
            error = &error as &(dyn std::error::Error + 'static),
            "a shell's cgroup could not be opened"
        ),
    }
}

// Kills every process left in the shell's cgroup and tries to remove it even if the kill failed.
fn end_open_cgroup(folder: &Path, directory: &File) {
    if let Err(error) = kill_cgroup(directory) {
        tracing::warn!(
            folder = %folder.display(),
            error = &error as &(dyn std::error::Error + 'static),
            "a shell's cgroup was not emptied"
        );
    }
    remove_cgroup(folder, directory);
}

fn remove_cgroup(folder: &Path, directory: &File) {
    let remove = || -> io::Result<()> {
        if entry_identity(folder)?.identity == open_file_identity(directory)? {
            fs::remove_dir(folder)?;
        }
        Ok(())
    };
    if let Err(error) = remove()
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(
            folder = %folder.display(),
            error = &error as &(dyn std::error::Error + 'static),
            "a shell's cgroup was not removed"
        );
    }
}

// Kills every process in the open cgroup and waits until none is left: through its kill
// switch where the kernel has one, else each listed process in turn. Fails with `TimedOut` past
// the bound, else with the system's error.
fn kill_cgroup(directory: &File) -> io::Result<()> {
    let give_up_at = Instant::now() + CGROUP_END_BOUND;
    match open_control(directory, KILL_FILE, OFlag::O_WRONLY) {
        Ok(mut kill) => {
            kill.write_all(b"1")?;
            wait_until_empty(directory, give_up_at)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            kill_each_member(directory, give_up_at)
        }
        Err(error) => Err(error),
    }
}

// Kill through a pin only after confirming membership again. Each new listing also starts the
// next pass, even when every member of the previous listing disappeared before the kill.
fn kill_each_member(directory: &File, give_up_at: Instant) -> io::Result<()> {
    let mut listed = read_member_ids(directory, give_up_at)?;
    while !listed.is_empty() {
        let mut pinned = Vec::with_capacity(listed.len());
        for id in listed {
            time_left(give_up_at)?;
            if let Some(member) = pin_running_process(id)? {
                let exited = member.wait_for_exit(Duration::ZERO)?;
                pinned.push((member, exited));
            }
        }
        listed = read_member_ids(directory, give_up_at)?;
        let mut killed = Vec::with_capacity(pinned.len());
        for (member, exited) in pinned {
            time_left(give_up_at)?;
            if !listed.contains(&member.id()) {
                continue;
            }
            if exited {
                // Ignore an exited process only if it still held its id through the new listing.
                if member.holds_id()? {
                    listed.remove(&member.id());
                }
            } else if member.kill()? {
                killed.push(member);
            }
        }
        for member in killed {
            if !member.wait_for_exit(time_left(give_up_at)?)? {
                return Err(cgroup_timeout());
            }
        }
    }
    Ok(())
}

// A membership change can repeat an id or extend a listing during the read.
fn read_member_ids(directory: &File, give_up_at: Instant) -> io::Result<HashSet<u32>> {
    time_left(give_up_at)?;
    let file = match open_control(directory, PROCESSES_FILE, OFlag::O_RDONLY) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(error) => return Err(error),
    };
    let mut ids = HashSet::new();
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    while reader.read_line(&mut line)? != 0 {
        time_left(give_up_at)?;
        let id = line
            .trim()
            .parse()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        ids.insert(id);
        line.clear();
    }
    Ok(ids)
}

fn time_left(give_up_at: Instant) -> io::Result<Duration> {
    let remaining = give_up_at.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(cgroup_timeout());
    }
    Ok(remaining)
}

fn cgroup_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "the shell's cgroup did not empty in time",
    )
}

// Waits until the cgroup's events file reads `populated 0`; the kernel marks the open file with a
// priority event at each change after its last read, so the wait spins on nothing. Fails with
// `TimedOut` past `give_up_at`.
fn wait_until_empty(directory: &File, give_up_at: Instant) -> io::Result<()> {
    let mut events = open_control(directory, EVENTS_FILE, OFlag::O_RDONLY)?;
    loop {
        let mut text = String::new();
        events.seek(SeekFrom::Start(0))?;
        events.read_to_string(&mut text)?;
        if text.lines().any(|line| line == "populated 0") {
            return Ok(());
        }
        let mut watched = libc::pollfd {
            fd: events.as_raw_fd(),
            events: libc::POLLPRI,
            revents: 0,
        };
        let remaining = time_left(give_up_at)?;
        let timeout = libc::c_int::try_from(remaining.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: `watched` is one live, writable `pollfd` on an open descriptor.
        let ready = unsafe { libc::poll(&raw mut watched, 1, timeout) };
        match ready {
            0 => return Err(cgroup_timeout()),
            ready if ready < 0 => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::process::ExitStatusExt as _;
    use std::path::Path;
    use std::process::{Child, Command};

    use super::{
        MountEntry, ShellCgroups, end_cgroup, end_leftover_shell_cgroups_in, own_cgroup_folder,
        take_delegated_cgroup, unified_mount,
    };
    use crate::{DaemonInstance, create_new_private_folder, short_socket_folder};

    // A mount table with a v1 controller mounted first and the unified hierarchy, its path escaped,
    // at `mount_point`.
    fn mount_info(mount_point: &Path) -> String {
        let escaped = mount_point.to_string_lossy().replace(' ', "\\040");
        format!(
            "30 24 0:26 / /sys/fs/cgroup/cpu rw,nosuid shared:9 - cgroup cgroup rw,cpu\n\
             31 24 0:27 / {escaped} rw,nosuid,nodev shared:10 - cgroup2 cgroup2 rw\n"
        )
    }

    // A child that waits, the cgroup tests' stand-in for a shell's process.
    fn waiting_child() -> Child {
        Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("the child starts")
    }

    fn mark_delegated(folder: &Path) {
        let path = CString::new(folder.as_os_str().as_bytes()).expect("a path holds no NUL");
        // SAFETY: the path and the name are live NUL-ended strings and the value is one live byte.
        let status = unsafe {
            libc::setxattr(
                path.as_ptr(),
                c"user.delegate".as_ptr(),
                b"1".as_ptr().cast(),
                1,
                0,
            )
        };
        assert_eq!(status, 0, "{}", std::io::Error::last_os_error());
    }

    // Fails when a cgroup is taken without the delegation mark, which makes cgroups below one
    // systemd manages, or in the root cgroup or with no unified hierarchy; or when the daemon is
    // left out of its `daemon` leaf, or the mount is read from the wrong line or field.
    #[test]
    fn only_a_delegated_cgroup_is_taken_with_the_daemon_moved_into_its_leaf() {
        let tree = tempfile::tempdir().expect("a scratch folder");
        let mount_point = tree.path().join("unified hierarchy");
        let own = mount_point.join("user.slice/app.service");
        fs::create_dir_all(&own).expect("the cgroup folder is made");
        let mount_info = mount_info(&mount_point);
        let own_cgroup = "1:cpu:/elsewhere\n0::/user.slice/app.service\n";

        let undelegated = take_delegated_cgroup(&mount_info, own_cgroup, 42);
        mark_delegated(&own);
        let root = take_delegated_cgroup(&mount_info, "0::/\n", 42);
        let no_unified =
            take_delegated_cgroup("30 24 0:26 / /x rw - cgroup cgroup rw\n", own_cgroup, 42);
        let delegated = take_delegated_cgroup(&mount_info, own_cgroup, 42);

        assert_eq!(undelegated.expect("the undelegated cgroup reads"), None);
        assert_eq!(root.expect("the root cgroup reads"), None);
        assert_eq!(no_unified.expect("the v1 tree reads"), None);
        assert_eq!(
            delegated.expect("the delegated cgroup reads"),
            Some(own.clone())
        );
        assert_eq!(
            fs::read_to_string(own.join("daemon/cgroup.procs")).expect("the leaf lists the daemon"),
            "42"
        );
    }

    // Fails when a mount's root other than `/` is not taken off the process's cgroup path, or a
    // cgroup outside that root is mapped below the mount point.
    #[test]
    fn a_cgroup_under_a_mount_s_own_root_is_found_below_its_mount_point() {
        let mount = unified_mount("40 30 0:30 /outer /mnt/cg rw - cgroup2 cgroup2 rw\n")
            .expect("the unified hierarchy is found");
        let MountEntry {
            root, mount_point, ..
        } = &mount;

        assert_eq!(root, Path::new("/outer"));
        assert_eq!(mount_point, Path::new("/mnt/cg"));
        assert_eq!(
            own_cgroup_folder(&mount, "0::/outer/app.service\n"),
            Some(Path::new("/mnt/cg/app.service").to_path_buf())
        );
        assert_eq!(own_cgroup_folder(&mount, "0::/elsewhere/x\n"), None);
    }

    // Fails when a cgroup with no kill switch, as before Linux 5.14, is left running, or is not
    // removed once its processes are gone.
    #[test]
    fn a_cgroup_with_no_kill_switch_has_each_listed_process_killed() {
        let tree = tempfile::tempdir().expect("a scratch folder");
        let mut child = waiting_child();
        let folder = tree.path().join("shell-1");
        fs::create_dir(&folder).expect("the cgroup folder is made");
        fs::write(folder.join("cgroup.procs"), format!("{}\n", child.id()))
            .expect("the cgroup lists the child");

        end_cgroup(&folder);
        let ended = child.wait().expect("the child is reaped");
        // A real cgroup's files go with it; a folder here keeps its list, so it is cleared and
        // ended again to show the removal is always tried.
        fs::remove_file(folder.join("cgroup.procs")).expect("the list is cleared");
        end_cgroup(&folder);

        assert_eq!(ended.signal(), Some(libc::SIGKILL));
        assert!(!folder.exists());
    }

    // A delegated parent may hold cgroups for several daemon instances at once.
    #[test]
    fn the_start_s_sweep_ends_only_its_own_shell_cgroups() {
        let tree = short_socket_folder().expect("a scratch folder");
        let account = ShellCgroups::new(tree.path().to_path_buf(), &DaemonInstance::Account);
        let fixture_home = tree.path().join("fixture");
        create_new_private_folder(&fixture_home).expect("a private fixture home");
        let fixture = DaemonInstance::isolated(&fixture_home).expect("an isolated daemon");
        let fixture_cgroups = ShellCgroups::new(tree.path().to_path_buf(), &fixture);
        let other_home = tree.path().join("other");
        create_new_private_folder(&other_home).expect("a separate fixture home");
        let other_fixture = DaemonInstance::isolated(&other_home).expect("an isolated daemon");
        let other_cgroups = ShellCgroups::new(tree.path().to_path_buf(), &other_fixture);
        let mut child = waiting_child();
        let empty = tree.path().join("shell-1");
        let populated = tree.path().join("shell-2");
        let daemon = tree.path().join("daemon");
        let fixture_leftover = fixture_cgroups.shell_path(3);
        let other_fixture_shell = other_cgroups.shell_path(4);
        for folder in [
            &empty,
            &populated,
            &daemon,
            &fixture_leftover,
            &other_fixture_shell,
        ] {
            fs::create_dir(folder).expect("the cgroup folder is made");
        }
        fs::write(populated.join("cgroup.procs"), format!("{}\n", child.id()))
            .expect("the cgroup lists the child");

        end_leftover_shell_cgroups_in(&fixture_cgroups);
        let account_shell_survived = child.try_wait().expect("the shell is read").is_none();
        let account_empty_survived = empty.exists();
        end_leftover_shell_cgroups_in(&account);
        let ended = child.wait().expect("the child is reaped");

        assert!(account_shell_survived);
        assert!(account_empty_survived);
        assert_eq!(ended.signal(), Some(libc::SIGKILL));
        assert!(!empty.exists());
        assert!(!fixture_leftover.exists());
        assert!(daemon.exists());
        assert!(other_fixture_shell.exists());
    }
}
