//! Which process is at the other end of a local connection, its parent and the program it runs.
//! Windows names the peers of an `AF_UNIX` socket or named pipe through their process ids.

use std::ffi::OsString;
use std::io::{self, ErrorKind};
use std::os::windows::ffi::OsStringExt as _;
use std::os::windows::io::AsRawHandle as _;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use interprocess::local_socket::tokio::Stream;
use interprocess::local_socket::traits::StreamCommon as _;
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FALSE};
use windows_sys::Win32::Networking::WinSock::{
    SIO_AF_UNIX_GETPEERPID, SOCKET, SOCKET_ERROR, WSAGetLastError, WSAIoctl,
};
use windows_sys::Win32::System::Threading::{
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW,
};

use crate::caller_process::ParentProcess;
use crate::socket::connection::{SocketUse, peer_read_error};
use crate::windows::error_codes::win32_code;
use crate::windows::pinned_process::{PinnedProcess, open_process};
use crate::windows::private_folder::{ParentAccess, hold_private_parent};
use crate::windows::process_start::read_parent_id;
use crate::windows::process_user::ProcessUser;
use crate::windows::socket::unix_domain::UnixDomainStream;

/// Pins the named pipe's peer and checks that its process token names this account. Returns
/// `None` for a peer that cannot be pinned, has exited or is no longer named by the pipe. Fails
/// with `PermissionDenied` for another account, or with the system's error on a refused read.
pub fn read_peer_process(stream: &Stream) -> io::Result<Option<PinnedProcess>> {
    let Some(process_id) = stream.peer_creds()?.pid() else {
        return Ok(None);
    };
    let Some(process) = pin_process_for_inspection(process_id)? else {
        return Ok(None);
    };
    let peer_user = ProcessUser::of_process(process.handle())?;
    if !ProcessUser::of_this_process()?.has_sid(peer_user.sid()) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "the named pipe peer belongs to another account",
        ));
    }
    if process.wait_for_exit(Duration::ZERO)? || stream.peer_creds()?.pid() != Some(process_id) {
        return Ok(None);
    }
    Ok(Some(process))
}

/// Windows reports only an id. Close the first connection without writing and open a new
/// one while holding the candidate process. Its id must match the new socket and its handle
/// must still be live after that read. A listener change fails the dial.
pub(crate) fn connect_pinned(
    path: &Path,
    purpose: SocketUse,
) -> io::Result<Option<(UnixDomainStream, PinnedProcess)>> {
    // All blocking work stays together so cancellation cannot release the directory guard in
    // the middle of a connect. A probe never receives a stream it could write to.
    let guarded = match purpose {
        SocketUse::Service => Some(hold_private_parent(path, ParentAccess::Existing)?),
        SocketUse::Probe => None,
    };
    let path = guarded.as_ref().map_or(path, |(path, _)| path.as_path());
    let probe = UnixDomainStream::connect_blocking(path)?;
    let Some(peer) = peer_id(&probe)
        .and_then(pin_live_process)
        .map_err(peer_read_error)?
    else {
        return Ok(None);
    };
    drop(probe);
    let stream = UnixDomainStream::connect_blocking(path)?;
    if peer_id(&stream).map_err(peer_read_error)? != peer.id() {
        return Err(io::Error::other("the service socket changed listeners"));
    }
    if purpose == SocketUse::Service {
        ProcessUser::check_service_peer(peer.handle()).map_err(peer_read_error)?;
    }
    if peer
        .wait_for_exit(Duration::ZERO)
        .map_err(peer_read_error)?
    {
        return Ok(None);
    }
    Ok(Some((stream, peer)))
}

// This id alone cannot identify a process that existed when the socket was opened.
fn peer_id(stream: &UnixDomainStream) -> io::Result<u32> {
    let mut process_id = 0_u32;
    let mut written = 0_u32;
    let size = u32::try_from(size_of::<u32>()).expect("a u32's size fits in a u32");
    // `SOCKET` is pointer-sized, so on the 64-bit Windows the daemon builds for every handle fits.
    let socket = SOCKET::try_from(stream.as_raw_socket())
        .expect("a socket handle fits in the system's socket type");
    // SAFETY: the socket is open for the call; the output buffer is a live `u32` of the size
    // given, which the call fills, with no input buffer, no overlapped operation and no
    // completion routine.
    let status = unsafe {
        WSAIoctl(
            socket,
            SIO_AF_UNIX_GETPEERPID,
            ptr::null(),
            0,
            (&raw mut process_id).cast(),
            size,
            &raw mut written,
            ptr::null_mut(),
            None,
        )
    };
    if status == SOCKET_ERROR {
        // SAFETY: the call takes nothing and reads this thread's last socket error.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    // Older versions of Windows fill in the id but report zero bytes.
    if (written != 0 && written != size) || process_id == 0 {
        return Err(io::Error::other("the socket names no peer process"));
    }
    Ok(process_id)
}

/// Pins a running process with only the rights to read it and wait for its exit. Answers
/// `None` for an ended or inaccessible process, or the system's error for another failure.
pub fn pin_process_for_inspection(id: u32) -> io::Result<Option<PinnedProcess>> {
    match pin_live_process(id) {
        Err(error) if win32_code(&error) == Some(ERROR_ACCESS_DENIED) => Ok(None),
        result => result,
    }
}

/// Pin with query and synchronization rights only. Returns no pin for a
/// process that has exited. Inaccessible processes and other OS errors fail
/// the check so a missing pin cannot authorize a competing writer.
pub fn pin_live_process(id: u32) -> io::Result<Option<PinnedProcess>> {
    let handle = match open_process(id, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE) {
        Ok(handle) => handle,
        Err(error) if win32_code(&error) == Some(ERROR_INVALID_PARAMETER) => return Ok(None),
        Err(error) => return Err(error),
    };
    let pinned = PinnedProcess {
        id,
        process: Some(Arc::new(handle)),
        job: None,
        job_handle: None,
    };
    if pinned.wait_for_exit(Duration::ZERO)? {
        return Ok(None);
    }
    Ok(Some(pinned))
}

/// The parent of the pinned process, pinned in turn. A parent no longer alive or whose id now
/// belongs to a later process ends the walk. Fails with the system's error if a read fails.
pub fn read_parent_process(process: &PinnedProcess) -> io::Result<ParentProcess> {
    let Some(child) = process.record()? else {
        return Ok(ParentProcess::Ended);
    };
    let Some(parent_id) = read_parent_id(process)? else {
        return Ok(ParentProcess::Ended);
    };
    let Some(parent) = pin_process_for_inspection(parent_id)? else {
        return Ok(ParentProcess::Root);
    };
    let Some(parent_record) = parent.record()? else {
        return Ok(ParentProcess::Root);
    };
    // The parent's numeric id stays on the child even after that parent ends. A process opening
    // under that id now can only be the original parent if it predates the child.
    if parent_record.start() >= child.start() {
        return Ok(ParentProcess::Root);
    }
    if process.wait_for_exit(Duration::ZERO)? {
        return Ok(ParentProcess::Ended);
    }
    Ok(ParentProcess::Pinned(parent))
}

/// The most UTF-16 units a program's path can take, its ending NUL included.
const LONGEST_PROGRAM_PATH: usize = 32_768;

/// The path of the program `process` runs, as the system names it through the pinned handle,
/// taken only once `process` is read still running after it; `None` once `process` has ended.
/// Fails with the system's error.
pub fn read_program_path(process: &PinnedProcess) -> io::Result<Option<PathBuf>> {
    let mut path = vec![0_u16; LONGEST_PROGRAM_PATH];
    let mut length = u32::try_from(path.len()).expect("the path buffer's length fits a u32");
    // SAFETY: the handle is open with the right to query the process for the call; `path` is a
    // live buffer of `length` units, which the call fills, writing back the units it wrote
    // without the ending NUL.
    let status = unsafe {
        QueryFullProcessImageNameW(
            process.handle().as_raw_handle(),
            PROCESS_NAME_WIN32,
            path.as_mut_ptr(),
            &raw mut length,
        )
    };
    if status == FALSE {
        return Err(io::Error::last_os_error());
    }
    if process.wait_for_exit(Duration::ZERO)? {
        return Ok(None);
    }
    path.truncate(usize::try_from(length).expect("a u32 fits a usize"));
    Ok(Some(PathBuf::from(OsString::from_wide(&path))))
}
