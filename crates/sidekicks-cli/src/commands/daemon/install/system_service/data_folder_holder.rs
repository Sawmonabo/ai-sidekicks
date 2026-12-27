//! Whether a background service holds an account's data folder, read without changing it, and
//! whether the account's system service holds it before and after installation.

use std::fs;
use std::io;
use std::path::Path;

use anyhow::Context as _;
use sidekicks_contracts::daemon::data::DAEMON_PROCESS_ID_FILE_NAME;
use sidekicks_contracts::daemon::lifecycle::SYSTEM_SERVICE_MODE;
use sidekicks_platforms::read_process_start;

use crate::daemon_program::is_same_program;

/// Whether the holder of the data folder at `data_folder` is this account's system service: the
/// recorded process runs only the system service mode, with the installed program
/// where given. A missing or invalid id names no holder. Fails when the id, the
/// process or the program's path cannot be read.
pub(super) fn is_system_service_holding(
    data_folder: &Path,
    installed: Option<&Path>,
) -> anyhow::Result<bool> {
    let path = data_folder.join(DAEMON_PROCESS_ID_FILE_NAME);
    let process_id = match fs::read_to_string(&path) {
        Ok(text) => text.trim().parse::<u32>().ok(),
        Err(failure) if failure.kind() == io::ErrorKind::NotFound => None,
        Err(failure) => {
            return Err(anyhow::Error::new(failure).context(format!(
                "could not read which process holds {}",
                data_folder.display()
            )));
        }
    };
    let Some(process_id) = process_id else {
        return Ok(false);
    };
    let start = read_process_start(process_id).with_context(|| {
        format!("could not read the process {process_id} that holds the data folder")
    })?;
    let Some(start) = start else {
        return Ok(false);
    };
    let [program, mode] = start.arguments.as_slice() else {
        return Ok(false);
    };
    if mode != SYSTEM_SERVICE_MODE {
        return Ok(false);
    }
    match installed {
        Some(expected) => is_same_program(Path::new(program), expected),
        None => Ok(true),
    }
}

#[cfg(test)]
mod tests {
    use sidekicks_contracts::daemon::data::DAEMON_PROCESS_ID_FILE_NAME;

    use super::is_system_service_holding;

    // Fails when any process whose id the holder wrote reads as the system service, its arguments
    // not read for the system service's mode: this test's own process runs no such mode.
    #[test]
    fn a_holder_that_is_not_the_system_service_reads_as_not_holding() {
        let data_folder = tempfile::tempdir().expect("a temporary data folder");
        std::fs::write(
            data_folder.path().join(DAEMON_PROCESS_ID_FILE_NAME),
            format!("{}\n", std::process::id()),
        )
        .expect("the process id is written");

        let is_holding = is_system_service_holding(data_folder.path(), None)
            .expect("the holder's process reads");

        assert!(
            !is_holding,
            "this test's own process read as the system service"
        );
    }
}
