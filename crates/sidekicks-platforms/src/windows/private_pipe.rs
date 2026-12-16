//! A named pipe of a fresh random name that only this user on this machine can open: the one
//! constructor the shell start's confirmation and the pipe child share.

use std::fmt::Write as _;
use std::io;

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::FALSE;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;

use crate::windows::process_user::UserOnlyDescriptor;

// The random bytes in a pipe name.
const PIPE_NAME_RANDOM_BYTES: usize = 16;

/// Makes the server end of a new pipe named `prefix`, this process's id, `-` and random bytes as
/// hex, with `options` and, over them, as the name's first and only instance, open to this user
/// alone and closed to remote clients; answers it and its name. Runs inside the runtime. Fails with
/// the system's error, `PermissionDenied` when a pipe of the drawn name already exists.
pub(crate) fn create_private_pipe(
    prefix: &str,
    options: &mut ServerOptions,
) -> io::Result<(NamedPipeServer, String)> {
    let name = random_pipe_name(prefix)?;
    let descriptor = UserOnlyDescriptor::new()?;
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>())
            .expect("the attributes' size fits a u32"),
        lpSecurityDescriptor: descriptor.as_raw(),
        bInheritHandle: FALSE,
    };
    // SAFETY: the attributes and the descriptor they point to live across the call.
    let pipe = unsafe {
        options
            .first_pipe_instance(true)
            .max_instances(1)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(&name, (&raw mut attributes).cast())
    }?;
    Ok((pipe, name))
}

/// A process-scoped name for a new pipe. The listener still claims it exclusively.
pub(crate) fn random_pipe_name(prefix: &str) -> io::Result<String> {
    let mut random = [0_u8; PIPE_NAME_RANDOM_BYTES];
    getrandom::fill(&mut random).map_err(io::Error::other)?;
    let mut name = format!("{prefix}{}-", std::process::id());
    for byte in random {
        write!(name, "{byte:02x}").expect("a string takes any text written to it");
    }
    Ok(name)
}
