//! The service's status file as the `daemon` commands read it while the service is not answering:
//! why its last start failed, and a stop that did not happen, each in the lines a command prints.

use std::io::{self, Write};

use anyhow::Context as _;
use jiff::{SignedDuration, Timestamp};
use sidekicks_client::service_status::{ServiceStatusReadError, read_service_status};
use sidekicks_contracts::daemon::lifecycle::DAEMON_STOP_DRAIN_BOUND_MS;
use sidekicks_contracts::daemon::service_status::{
    DaemonCannotStart, DaemonCannotStop, DaemonStopping, ServiceStatusFile,
};
use sidekicks_contracts::daemon::status;
use sidekicks_platforms::{DaemonInstance, DaemonRunFolder, pin_identified_process};

use crate::commands::daemon::status::ended_lines;

/// What a failed stop's line starts with, before its reason.
const COULD_NOT_STOP_PREFIX: &str = "Couldn't stop · ";

/// Who reads a stop's record: `status`, for which a step within the stop's drain bound is a stop
/// still under way, or `stop`, which waited for its stop to end, so any step still running failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopRecordReader {
    /// `sidekicks daemon status`.
    Status,
    /// `sidekicks daemon stop`, once its stop ended.
    Stop,
}

/// The status file in the instance's run folder; `None` where there is none or its bytes do not
/// parse, which a power loss can leave and which writes a warning to `stderr`. Fails as the run
/// folder's lookup, the file's read other than a missing file, or that warning's write does.
pub(crate) fn read_status_file(
    instance: &DaemonInstance,
    stderr: &mut impl Write,
) -> anyhow::Result<Option<ServiceStatusFile>> {
    let run_folder = instance
        .run_folder()
        .context("could not find where the background service records its status")?;
    read_status_file_at(&run_folder, stderr)
}

/// [`read_status_file`] in the selected run folder.
pub(crate) fn read_status_file_at(
    run_folder: &DaemonRunFolder,
    stderr: &mut impl Write,
) -> anyhow::Result<Option<ServiceStatusFile>> {
    match read_service_status(run_folder) {
        Ok(file) => Ok(file),
        Err(unparsed @ ServiceStatusReadError::Unparsed { .. }) => {
            writeln!(stderr, "warning: {:#}", anyhow::Error::new(unparsed))?;
            Ok(None)
        }
        Err(unread @ ServiceStatusReadError::Read { .. }) => Err(unread.into()),
    }
}

/// Why the service's last start failed, from its status file; `None` where it wrote none or the
/// file holds another fact. Fails as [`read_status_file`] does.
pub(crate) fn read_cannot_start(
    instance: &DaemonInstance,
    stderr: &mut impl Write,
) -> anyhow::Result<Option<DaemonCannotStart>> {
    Ok(match read_status_file(instance, stderr)? {
        Some(ServiceStatusFile::CannotStart(cannot_start)) => Some(cannot_start),
        Some(ServiceStatusFile::Stopping(_) | ServiceStatusFile::CannotStop(_)) | None => None,
    })
}

/// The reason's lines, each ended by a newline: one sentence, or a title over one line.
pub(crate) fn describe_cannot_start(cannot_start: &DaemonCannotStart) -> String {
    let lines = match cannot_start {
        DaemonCannotStart::ConnectionNameTaken {} => {
            vec![status::DAEMON_CONNECTION_NAME_TAKEN.to_owned()]
        }
        DaemonCannotStart::TurnedOffInLoginItems {} => {
            vec![status::DAEMON_LOGIN_ITEMS_DISABLED.to_owned()]
        }
        DaemonCannotStart::SavedSessionsUnrepaired { aside_folder } => vec![
            status::DAEMON_REPAIR_FAILED.to_owned(),
            status::DAEMON_REPAIR_ACTION.to_owned(),
            format!("Folder  {}", aside_folder.as_str()),
        ],
        DaemonCannotStart::TokenFileMissing {} => vec![status::DAEMON_TOKEN_MISSING.to_owned()],
    };
    ended_lines(&lines)
}

/// `Couldn't stop · ` and its reason, one line ended by a newline, where `file` holds a stop that
/// did not happen: a stop that could not keep the person's Stop, whatever its process, or a step
/// still running in the process the record names, for `status` only once past the stop's bound;
/// `None` for any other fact, and for a step whose process has ended. Fails as the process's pin
/// does.
pub(crate) fn describe_failed_stop(
    file: &ServiceStatusFile,
    reader: StopRecordReader,
) -> io::Result<Option<String>> {
    let reason = match file {
        ServiceStatusFile::CannotStart(_) => return Ok(None),
        ServiceStatusFile::CannotStop(DaemonCannotStop::StopIntent {}) => {
            format!(
                "the background service {}",
                status::DAEMON_STOP_INTENT_FAILED
            )
        }
        ServiceStatusFile::Stopping(stopping) => {
            let is_under_way = reader == StopRecordReader::Status && !is_past_stop_bound(stopping);
            if is_under_way || pin_identified_process(&stopping.process)?.is_none() {
                return Ok(None);
            }
            format!("the background service is still {}", stopping.step.phrase())
        }
    };
    Ok(Some(format!("{COULD_NOT_STOP_PREFIX}{reason}\n")))
}

/// Whether the stop `stopping` records began longer ago than the stop's drain bound; a start that
/// does not read counts as past it.
fn is_past_stop_bound(stopping: &DaemonStopping) -> bool {
    let bound = SignedDuration::from_millis(
        i64::try_from(DAEMON_STOP_DRAIN_BOUND_MS).expect("the drain bound fits 64 bits"),
    );
    stopping
        .stop_started
        .timestamp()
        .is_none_or(|started| Timestamp::now().duration_since(started) >= bound)
}

/// Write a complete or deliberately torn record with the daemon's normal file permissions.
#[cfg(test)]
pub(super) fn write_status_fixture(root: &std::path::Path, bytes: &[u8]) -> DaemonRunFolder {
    let folder_path = root.join("run");
    sidekicks_platforms::create_private_run_folder(&folder_path).expect("a private run folder");
    let run = DaemonRunFolder {
        status_path: folder_path.join(DaemonRunFolder::STATUS_FILE_NAME),
        socket_path: folder_path.join("daemon.sock"),
        token_path: folder_path.join("daemon.token"),
        folder_path,
    };
    sidekicks_std::file::atomic_write::write_without_flush(
        &run.status_path,
        bytes,
        sidekicks_platforms::RUN_FOLDER_FILE_MODE,
    )
    .expect("the status file is written");
    run
}

#[cfg(test)]
mod tests {
    use super::{read_status_file_at, write_status_fixture};

    #[test]
    fn a_torn_service_status_record_warns_and_still_allows_status_to_be_read() {
        let folder = tempfile::tempdir().expect("a temporary folder");
        let run = write_status_fixture(folder.path(), br#"{"cannotStop":{"reason":"stop"#);
        let mut stderr = Vec::new();

        let file = read_status_file_at(&run, &mut stderr).expect("the status file's read answers");

        assert_eq!(file, None);
        let stderr = String::from_utf8(stderr).expect("UTF-8");
        assert!(
            stderr.contains(&run.status_path.display().to_string()),
            "{stderr}"
        );
    }
}
