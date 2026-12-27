//! Native control plane for the operator's own relay.

use std::io::{self, Write as _};
use std::process::ExitCode;

fn main() -> ExitCode {
    match sidekicks_control_plane::server::native::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _reported = writeln!(io::stderr().lock(), "{error}");
            ExitCode::FAILURE
        }
    }
}
