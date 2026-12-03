//! The daemon's local named-pipe listener, with an access list that admits only this account.

use std::io::{self, ErrorKind};
use std::path::Path;

use interprocess::local_socket::tokio::Listener;
use interprocess::local_socket::{GenericFilePath, ListenerOptions, ToFsName};
use interprocess::os::windows::local_socket::ListenerOptionsExt as _;
use interprocess::os::windows::security_descriptor::{
    AsSecurityDescriptorExt as _, BorrowedSecurityDescriptor,
};

use crate::windows::process_user::UserOnlyDescriptor;
use crate::windows::socket::path::is_local_pipe_path;

/// Whether [`bind_socket_listener`] accepts a filesystem socket path, as Unix fixtures use: no
/// on Windows, where the daemon listens on a local named pipe.
#[cfg(any(test, feature = "test-support"))]
pub const CAN_BIND_A_SOCKET_LISTENER: bool = false;

/// Binds `socket_path` as this account's named pipe, limited to local clients. Runs inside a
/// Tokio runtime. Fails with `InvalidInput` outside the local pipe namespace, `PermissionDenied`
/// when the first instance cannot be created, and with the system's error otherwise.
pub fn bind_socket_listener(socket_path: &Path) -> io::Result<Listener> {
    if !is_local_pipe_path(socket_path) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "the socket path must name a local named pipe",
        ));
    }
    let name = socket_path.to_fs_name::<GenericFilePath>()?;
    let descriptor = UserOnlyDescriptor::new()?;
    // SAFETY: `descriptor` holds the valid OS allocation until the owned copy is made.
    let security =
        unsafe { BorrowedSecurityDescriptor::from_ptr(descriptor.as_raw()) }.to_owned_sd()?;
    // Interprocess creates the first instance exclusively, rejects remote clients, and keeps
    // these options for each replacement instance.
    ListenerOptions::new()
        .name(name)
        .security_descriptor(security)
        .create_tokio()
}
