//! The process at the other end of a local connection on Linux, pinned by a process descriptor the
//! kernel recorded at the connect, and a pinned process's parent, pinned the same way, and the
//! program it runs, each read checked against the pinned process's descriptor, so a reused process
//! id is never read.

use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd as _, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;

use interprocess::local_socket::tokio::Stream;

use crate::PinnedProcess;
use crate::linux::pinned_process::descriptor_process_id;
use crate::linux::read_process_stat_fields;

// The stat file's field holding the parent's id.
const PARENT_FIELD: usize = 4;

/// The process at the other end of `stream`, the one that connected (or listened, on a socket the
/// daemon dialed), pinned by the descriptor the kernel took at the connect. `None` when that
/// process has been reaped; fails with the system's error otherwise, `ENOPROTOOPT` on a kernel
/// before 6.5, which records no descriptor, and `Other` for a process outside this pid namespace.
pub fn read_peer_process(stream: &Stream) -> io::Result<Option<PinnedProcess>> {
    let Stream::UdSocket(socket) = stream;
    socket_peer(socket.inner())
}

/// Pin the socket's recorded peer, including the creator of a connected socket pair.
pub(super) fn socket_peer(socket: &impl AsRawFd) -> io::Result<Option<PinnedProcess>> {
    let mut descriptor: libc::c_int = -1;
    let mut length = libc::socklen_t::try_from(size_of::<libc::c_int>())
        .expect("an int's size fits in a socklen_t");
    // SAFETY: the socket is open for the call, and the buffer is a live `c_int` of the length
    // given, which the call fills with a new descriptor this process then owns.
    let status = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERPIDFD,
            (&raw mut descriptor).cast(),
            &raw mut length,
        )
    };
    if status != 0 {
        let error = io::Error::last_os_error();
        // Kernels before 6.16 refuse a peer already reaped with `EINVAL`.
        if error.raw_os_error() == Some(libc::EINVAL) {
            return Ok(None);
        }
        return Err(error);
    }
    // SAFETY: the call succeeded, so `descriptor` is a new open descriptor nothing else owns.
    let descriptor = unsafe { OwnedFd::from_raw_fd(descriptor) };
    let Some(id) = descriptor_process_id(descriptor.as_raw_fd())? else {
        return Ok(None);
    };
    Ok(Some(PinnedProcess {
        id,
        descriptor: Arc::new(descriptor),
    }))
}

/// The path of the program `process` runs, read from its `exe` link, every link resolved and a
/// program whose file was since removed or replaced marked ` (deleted)`, taken only once its
/// descriptor still names a live process after it; `None` once `process` has ended. Fails with the
/// system's error.
pub fn read_program_path(process: &PinnedProcess) -> io::Result<Option<PathBuf>> {
    let path = match std::fs::read_link(format!("/proc/{}/exe", process.id)) {
        Ok(path) => path,
        // An ended process, reaped or not, has no program link left.
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !process.holds_id()? {
        return Ok(None);
    }
    Ok(Some(path))
}

/// `process`'s parent's id from its stat file, `None` once it has been reaped. The read names
/// `process` only if its descriptor still names a live process after it, so that is checked.
pub(crate) fn read_parent_id(process: &PinnedProcess) -> io::Result<Option<u32>> {
    let Some([parent]) = read_process_stat_fields(process.id, [PARENT_FIELD])? else {
        return Ok(None);
    };
    if !process.holds_id()? {
        return Ok(None);
    }
    parent
        .parse()
        .map(Some)
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use interprocess::local_socket::tokio::Stream;
    use interprocess::os::unix::uds_local_socket::tokio::Stream as UnixSocketStream;

    use super::read_peer_process;
    use crate::test_program::{harness_test_name, this_test_arguments};
    use crate::{
        ParentProcess, PinnedProcess, open_file_identity, pin_child_process, read_parent_process,
        read_verified_helper_arguments,
    };

    #[test]
    #[ignore = "run only as the child whose executable is checked"]
    fn waits_for_the_executable_check() {
        let mut output = std::io::stdout().lock();
        writeln!(output, "ready for the executable check").expect("the child announces readiness");
        output.flush().expect("the readiness line is sent");
        std::io::stdin()
            .read_line(&mut String::new())
            .expect("the child waits until its input closes");
    }

    #[test]
    fn pins_this_process_as_its_own_peer_and_its_parent_until_each_ends() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .expect("a runtime");
        let _entered = runtime.enter();
        let (near, far) = tokio::net::UnixStream::pair().expect("a connected socket pair");
        let stream = Stream::from(UnixSocketStream::from(near));

        let peer = read_peer_process(&stream)
            .expect("the peer reads")
            .expect("the peer runs");
        assert_eq!(peer.id(), std::process::id());
        // The descriptor recorded at the connect outlives the other end.
        drop(far);
        assert!(
            read_peer_process(&stream)
                .expect("a closed peer reads")
                .is_some()
        );
        match read_parent_process(&peer).expect("the parent reads") {
            ParentProcess::Pinned(parent) => {
                assert_eq!(parent.id(), std::os::unix::process::parent_id());
            }
            other @ (ParentProcess::Root | ParentProcess::Ended) => {
                panic!("expected the parent, got {other:?}")
            }
        }

        let test_program = std::env::current_exe().expect("the test's own executable");
        let folder = tempfile::tempdir_in(test_program.parent().expect("the build output folder"))
            .expect("a folder on the executable's filesystem");
        let helper_program = folder.path().join("command-helper");
        fs::hard_link(&test_program, &helper_program).expect("the helper executable is linked");
        let image = open_file_identity(&File::open(&helper_program).expect("the image opens"))
            .expect("the image has an identity");
        let helper_test = harness_test_name(module_path!(), "waits_for_the_executable_check");
        let mut child = Command::new(&helper_program)
            .args(this_test_arguments(&helper_test))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the child starts");
        let mut output =
            BufReader::new(child.stdout.take().expect("the child's output is piped")).lines();
        assert!(output.any(|line| {
            line.expect("the child's output reads")
                .ends_with("ready for the executable check")
        }));
        let pinned = pin_child_process(child.id()).expect("the child's descriptor opens");
        fs::remove_file(&helper_program).expect("the running image's alias is unlinked");
        fs::write(&helper_program, b"replacement").expect("the alias now names another file");
        let inspected = read_verified_helper_arguments(&pinned, &[image]);
        drop(child.stdin.take());
        assert!(
            pinned
                .wait_for_exit(Duration::from_secs(5))
                .expect("wait for the child to exit")
        );
        let exited = read_verified_helper_arguments(&pinned, &[image]);
        assert!(child.wait().expect("the child is reaped").success());
        assert_eq!(
            inspected.expect("the running image reads"),
            Some((
                image,
                "command-helper".into(),
                [Some("--exact".into()), Some(helper_test)]
            ))
        );
        assert!(
            exited
                .expect("an exited helper's image is absent")
                .is_none()
        );

        // A descriptor whose process was reaped pins nothing, though the id beside it still runs.
        let reaped = PinnedProcess {
            id: std::process::id(),
            descriptor: pinned.descriptor,
        };
        assert!(matches!(
            read_parent_process(&reaped).expect("a reaped process reads"),
            ParentProcess::Ended
        ));
    }
}
