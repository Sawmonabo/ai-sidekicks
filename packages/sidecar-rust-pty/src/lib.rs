//! The sidecar's modules, shared by the binary (`src/main.rs`) and the integration tests in
//! `tests/`.

#![cfg_attr(
    unix,
    expect(
        unsafe_code,
        reason = "the sidecar calls the POSIX process signal interface"
    )
)]

use std::fmt::Arguments;
use std::io::{self, Write as _};

pub mod framing;
pub mod protocol;
pub mod session;

#[cfg(target_os = "windows")]
pub mod kill_translation;
#[cfg(target_os = "windows")]
pub mod tree_kill;
#[cfg(target_os = "windows")]
pub mod wsl_pass_through;

/// Writes one diagnostic line to standard error.
pub fn write_error_line(arguments: Arguments<'_>) {
    writeln!(io::stderr().lock(), "{arguments}").expect("writing a diagnostic to stderr failed");
}
