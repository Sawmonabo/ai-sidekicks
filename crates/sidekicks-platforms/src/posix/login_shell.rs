//! The account's login shell on macOS and Linux, read from the user database; how a shell is
//! started as a login shell; and on macOS the account's own temporary folder a login session gets.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use crate::posix::current_user::read_current_user;
use crate::session_child::SessionCommand;

/// Native environment names redirected to a private home before launch.
pub const PRIVATE_HOME_VARIABLES: [&str; 1] = ["HOME"];

/// A private service's command environment, independent of shell profiles and inherited secrets.
pub fn isolated_service_environment(home: &Path) -> Vec<(String, String)> {
    let home = home.to_string_lossy().into_owned();
    let mut environment =
        Vec::from(PRIVATE_HOME_VARIABLES.map(|name| (name.to_owned(), home.clone())));
    environment.extend([
        ("TMPDIR".to_owned(), home),
        ("PATH".to_owned(), "/usr/local/bin:/usr/bin:/bin".to_owned()),
    ]);
    environment
}

/// The login shell the user database names for the account this process runs as, read at each
/// call; `None` when the entry names none. Fails with the system's error from the read, and with
/// `NotFound` when the account has no entry.
pub fn login_shell() -> io::Result<Option<PathBuf>> {
    Ok(read_current_user()?.login_shell)
}

/// Names `command`'s program `shell` as `login` names a login shell: its name, the first word it
/// reads of its own command line, is the shell's file name after a `-`. A shell that takes
/// no login switch beside others, as csh and tcsh, reads a login only this way.
pub fn name_as_login_shell(command: &mut SessionCommand, shell: &Path) {
    let mut name = OsString::from("-");
    name.push(shell.file_name().unwrap_or(shell.as_os_str()));
    command.argument_zero = name;
}

/// The account's own temporary folder, the `TMPDIR` a login session gets: on macOS the folder the
/// system keeps per account (`_CS_DARWIN_USER_TEMP_DIR`), as the system writes it; `None` on Linux,
/// whose login sets none. Fails with the system's error.
#[cfg_attr(
    target_os = "linux",
    expect(
        clippy::unnecessary_wraps,
        reason = "the macOS read of the folder can fail"
    )
)]
pub(crate) fn user_temporary_folder() -> io::Result<Option<String>> {
    #[cfg(target_os = "macos")]
    return read_configuration_text(libc::_CS_DARWIN_USER_TEMP_DIR).map(Some);
    #[cfg(target_os = "linux")]
    Ok(None)
}

// A configuration text `confstr` answers for `name`, read into a buffer of the length it asks for.
#[cfg(target_os = "macos")]
fn read_configuration_text(name: libc::c_int) -> io::Result<String> {
    // SAFETY: a null buffer of length 0 asks only for the length the text needs, NUL included.
    let length = unsafe { libc::confstr(name, std::ptr::null_mut(), 0) };
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0_u8; length];
    // SAFETY: the buffer is live and writable for `length` bytes, which the call fills.
    let written = unsafe { libc::confstr(name, buffer.as_mut_ptr().cast(), length) };
    if written == 0 || written > length {
        return Err(io::Error::last_os_error());
    }
    buffer.truncate(written - 1);
    String::from_utf8(buffer).map_err(io::Error::other)
}
