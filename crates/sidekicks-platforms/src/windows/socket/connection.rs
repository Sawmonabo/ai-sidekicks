//! A connection to the daemon's named pipe on Windows: opened at identification level, so the
//! server can learn who connects but never act as them, waited for while every instance of the
//! pipe is busy, and checked to be served by a process of this account before the caller writes a
//! byte, so a process of another account holding the name cannot pose as the daemon.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::{AsRawHandle as _, OwnedHandle};
use std::path::Path;
use std::time::Duration;

use interprocess::local_socket::tokio::Stream;
use interprocess::os::windows::named_pipe::local_socket::tokio::Stream as NamedPipeStream;
use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, FALSE};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, SECURITY_IDENTIFICATION};
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;

use crate::windows::error_codes::win32_code;
use crate::windows::process_user::ProcessUser;
use crate::windows::socket::path::is_local_pipe_path;

// The wait between two opens of a pipe whose every instance is busy, as tokio's own client waits.
const PIPE_BUSY_WAIT: Duration = Duration::from_millis(50);

// The opens a busy pipe gets, `PIPE_BUSY_WAIT` apart, before its connect fails with
// `ERROR_PIPE_BUSY`.
const PIPE_BUSY_ATTEMPTS: u32 = 40;

/// Connects to the named pipe at `socket_path`: opened for overlapped reads and writes at
/// identification level, opened up to 40 times, 50 ms apart, while every instance is busy, and
/// refused unless a process of this account serves it. Fails with the system's error,
/// `InvalidInput` for a path outside the local pipe namespace, `NotFound` when no server holds
/// the name, and `PermissionDenied` when another account's process serves it.
pub async fn connect_socket(socket_path: &Path) -> io::Result<Stream> {
    connect_pipe_served_by(socket_path, &ProcessUser::of_this_process()?).await
}

// Connects to the pipe at `socket_path`, refused before the stream exists unless a process
// running as `user` serves it.
async fn connect_pipe_served_by(socket_path: &Path, user: &ProcessUser) -> io::Result<Stream> {
    if !is_local_pipe_path(socket_path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the socket path must name a local named pipe",
        ));
    }
    let pipe = OwnedHandle::from(open_pipe(socket_path).await?);
    check_pipe_server(&pipe, user)?;
    Ok(NamedPipeStream::try_from(pipe)
        .map_err(io::Error::from)?
        .into())
}

// Opens the pipe, again after each wait while every instance is busy.
async fn open_pipe(socket_path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_OVERLAPPED)
        .security_qos_flags(SECURITY_IDENTIFICATION);
    let mut attempt = 1;
    loop {
        match options.open(socket_path) {
            Err(error)
                if win32_code(&error) == Some(ERROR_PIPE_BUSY) && attempt < PIPE_BUSY_ATTEMPTS =>
            {
                attempt += 1;
                tokio::time::sleep(PIPE_BUSY_WAIT).await;
            }
            opened => return opened,
        }
    }
}

// Refuses the pipe unless the process serving it runs as `user`.
fn check_pipe_server(pipe: &OwnedHandle, user: &ProcessUser) -> io::Result<()> {
    let mut server_id = 0_u32;
    // SAFETY: the handle is an open pipe, and the call writes the server's id into the local.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &raw mut server_id) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    let server_user = ProcessUser::of_process_id(server_id)?;
    if !user.has_sid(server_user.sid()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the named pipe is served by another account's process",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::path::PathBuf;
    use std::time::Duration;

    use interprocess::local_socket::traits::tokio::Listener as _;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use windows_sys::Win32::Security::WinNullSid;

    use super::{connect_pipe_served_by, connect_socket};
    use crate::windows::process_user::ProcessUser;
    use crate::{bind_socket_listener, pin_process_for_inspection, read_peer_process};

    #[tokio::test]
    async fn a_local_pipe_keeps_its_first_owner_and_checks_both_processes() {
        let socket = PathBuf::from(format!(
            r"\\.\pipe\ai-sidekicks-test-listener-{}",
            std::process::id()
        ));
        let listener = bind_socket_listener(&socket).expect("the local pipe binds");
        let occupied = bind_socket_listener(&socket).expect_err("the first listener owns the pipe");
        assert_eq!(occupied.kind(), ErrorKind::PermissionDenied);

        tokio::time::timeout(Duration::from_secs(5), async {
            let different_user = ProcessUser::of_well_known_account(WinNullSid);
            let (refused, peer) = tokio::join!(
                connect_pipe_served_by(&socket, &different_user),
                listener.accept()
            );
            let mut peer = peer.expect("the refused client reached the pipe");
            let refusal = refused.expect_err("a server with a different SID is refused");
            let mut received = Vec::new();
            peer.read_to_end(&mut received)
                .await
                .expect("the refused client closes its end");
            assert_eq!(refusal.kind(), ErrorKind::PermissionDenied, "{refusal:?}");
            assert!(received.is_empty(), "the refused client wrote {received:?}");
            drop(peer);

            let (client, server) = tokio::join!(connect_socket(&socket), listener.accept());
            let mut client = client.expect("the same account can connect");
            let mut server = server.expect("the listener accepts the client");
            let peer = read_peer_process(&server)
                .expect("the peer is verified")
                .expect("the live peer is pinned");
            let own = pin_process_for_inspection(std::process::id())
                .expect("the test's process reads")
                .expect("the test's process is live");
            assert_eq!(
                peer.record().expect("the peer's record"),
                own.record().expect("our record")
            );

            client.write_all(b"token").await.expect("the client writes");
            let mut received = [0_u8; 5];
            server
                .read_exact(&mut received)
                .await
                .expect("the server reads");
            assert_eq!(&received, b"token");
        })
        .await
        .expect("the pipe serves the verified peer in time");
    }
}
