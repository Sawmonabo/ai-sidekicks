//! Opening an address, such as an app link, in the application the system has registered for its
//! scheme, whether a browser opened from this process reaches the person it is for, and the opener
//! that opens nothing; each platform's module makes the system's own call and holds the system's
//! own reach rule, and this one holds the answer all of them give when no application is
//! registered and the reach rule all of them share.

use std::io::{self, ErrorKind};

#[cfg(target_os = "linux")]
use crate::linux::address_opening::can_reach_display;
#[cfg(target_os = "macos")]
use crate::macos::address_opening::can_reach_display;
#[cfg(target_os = "windows")]
use crate::windows::address_opening::can_reach_display;

/// A program the `BROWSER` variable can name that opens nothing, so a program that opens its
/// addresses through that variable opens no browser on this machine; whether it runs and how it
/// exits is not relied on.
#[cfg(unix)]
pub const NO_BROWSER_OPENER: &str = "/usr/bin/true";

/// A program the `BROWSER` variable can name that opens nothing, so a program that opens its
/// addresses through that variable opens no browser on this machine. Windows ships no program
/// that does nothing, so this is a name no Windows system folder holds: with none of that name on
/// the path nothing starts, and one a tool kit put there does nothing; whether it runs and how it
/// exits is not relied on.
#[cfg(windows)]
pub const NO_BROWSER_OPENER: &str = "true";

/// The variables an SSH login sets, any one of which says the person sits at another machine.
const SSH_LOGIN_VARIABLES: [&str; 3] = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"];

/// The error every platform answers when the system reports no application registered for an
/// address's scheme: `NotFound`, the one kind a caller reads as "no handler".
pub(crate) fn no_handler_error() -> io::Error {
    io::Error::new(
        ErrorKind::NotFound,
        "no application is registered to open this address",
    )
}

/// Whether a browser opened from this process, in `environment`, shows where its person is. No in
/// an SSH login (`SSH_CONNECTION`, `SSH_CLIENT` or `SSH_TTY` set) on every system; on macOS, when
/// the process's security session has no graphics access or was made over the network; on Linux,
/// when none of `DISPLAY`, `WAYLAND_DISPLAY` and `MIR_SOCKET` is set and not empty, or, inside a
/// WSL distribution, whatever the display, when its interop with Windows is off; on Windows, when
/// the process's window station has no visible display, as a service's has none. It reads
/// `environment`, never the process's own, and may read a file or make a system call, so it runs
/// off an async runtime's threads.
pub fn can_open_browser(environment: &[(String, String)]) -> bool {
    !is_ssh_login(environment) && can_reach_display(environment)
}

/// Checks this terminal's own environment and display before starting a browser sign-in.
/// Like [`can_open_browser`], this can block on the system's answer.
pub fn can_open_browser_here() -> bool {
    let names = SSH_LOGIN_VARIABLES.into_iter();
    #[cfg(target_os = "linux")]
    let names = names.chain(crate::linux::address_opening::DISPLAY_VARIABLES);
    let environment = names
        .filter_map(|name| {
            std::env::var_os(name)
                .map(|value| (name.to_owned(), value.to_string_lossy().into_owned()))
        })
        .collect::<Vec<_>>();
    can_open_browser(&environment)
}

// Whether `environment` is an SSH login's, by any of its variables set.
fn is_ssh_login(environment: &[(String, String)]) -> bool {
    environment
        .iter()
        .any(|(name, _)| SSH_LOGIN_VARIABLES.contains(&name.as_str()))
}
