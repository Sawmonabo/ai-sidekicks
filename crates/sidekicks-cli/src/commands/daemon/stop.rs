//! `sidekicks daemon stop`: asks first, naming for each provider how many of its sessions typed in
//! a terminal the stop disconnects, then ends the background service through the one ending.
//! An absent listener counts as stopped unless a scheduled process still needs to be stopped.
//! A repairing service accepts the stop on its refused link. The status file says whether it
//! happened: a stop that could not keep the person's Stop, or a step still running, is a stop that
//! did not.

use std::io::Write;
use std::pin::pin;
use std::time::Duration;

use anyhow::Context as _;
use clap::Args;
use futures::FutureExt as _;
use sidekicks_client::daemon_connection::{DaemonConnection, DaemonEndpoint, OpenedConnection};
use sidekicks_client::daemon_ending::{DaemonEnd, DaemonEndingVerb};
use sidekicks_client::error::ClientError;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::session::controls::methods::{
    ProviderTerminalSessionList, ProviderTerminalSessionListResponse,
};
use sidekicks_platforms::service::scheduled_service;
use sidekicks_platforms::{DaemonRunFolder, ServiceOwner, service_registration};
use sidekicks_std::number::LocalNumberFormat;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::command_context::CommandContext;
use crate::commands::daemon::ending::end_running_daemon;
use crate::commands::daemon::registration::read_schedule;
use crate::commands::daemon::service_status::{
    StopRecordReader, describe_failed_stop, read_status_file_at,
};
use crate::commands::daemon::start::has_system_service_to_start;
use crate::confirmation::{ConfirmationArgs, confirm};
use crate::connected_command::{daemon_endpoint, run_listening_for_ctrl_c, with_cancellation};
use crate::exit_codes::ExitCode;

/// The question the stop asks before it ends anything.
const STOP_QUESTION: &str = "Stop the background service? Work in flight stops, and nothing new \
                             starts until it is running again.";

/// The question's line in place of the counts when the sessions typed in a terminal could not be
/// read in time.
const COUNT_UNREAD_LINE: &str =
    "Couldn't count the sessions typed in a terminal. Any there will disconnect.";

/// How long the question waits for the sessions typed in a terminal before it asks without them.
const TERMINAL_SESSION_READ_BOUND: Duration = Duration::from_secs(3);

/// The line for a service that was not running.
const NOT_RUNNING_LINE: &str = "The background service is not running.\n";

/// The line for a stop that happened.
const STOPPED_LINE: &str = "Stopped the background service.\n";

/// `daemon stop`'s option.
#[derive(Debug, Args)]
pub(crate) struct StopArgs {
    #[command(flatten)]
    confirmation: ConfirmationArgs,
    /// The account half of a confirmed system service restart.
    #[arg(long, hide = true, requires = "yes")]
    for_system_restart: bool,
}

/// What the stop's question found out.
enum StopAnswer {
    /// Nothing answered, so nothing was asked.
    NotRunning,
    /// The person said no.
    Declined,
    /// The person said yes, or `--yes` said it.
    Confirmed,
}

/// The sessions typed in a terminal the question names.
enum TerminalSessionCount {
    /// A service repairing its database file runs none.
    NotRead,
    /// The read failed or passed its bound.
    Unread,
    /// The service's answer.
    Read(ProviderTerminalSessionListResponse),
}

/// What a stop that ended says.
#[derive(Debug, PartialEq, Eq)]
enum StopReport {
    /// The stop happened, or nothing was running: the line for stdout.
    Done(&'static str),
    /// The stop did not happen: `Couldn't stop · ` and its reason, for stderr.
    CouldNotStop(String),
}

/// Stops the background service once the person confirms: the outcome's line on stdout and 0,
/// nothing for a no, and `Couldn't stop · ` with its reason on stderr and 75 where the status file
/// says the stop did not happen. Fails with `CommandFailure::ConfirmationUnavailable` with no
/// terminal and no `--yes`, `ClientError::Canceled` after a Ctrl-C, on a failed connection
/// unless the listener is absent, and as the ending, the status file's read or a write fails.
pub(crate) fn stop<Output: Write, ErrorOutput: Write>(
    args: &StopArgs,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let instance = &context.instance;
    let verb = if args.for_system_restart {
        anyhow::ensure!(
            instance.isolated_home().is_none()
                && service_registration()
                    .map(has_system_service_to_start)
                    .transpose()?
                    == Some(true),
            "The system service for this account is unavailable."
        );
        DaemonEndingVerb::Restart
    } else {
        DaemonEndingVerb::Stop
    };
    let mut cancel_restart = None;
    let mut scheduled = false;
    if instance.isolated_home().is_none()
        && let Some(schedule) = scheduled_service()
        && let Some(cancel) = schedule.cancel_restart
    {
        let startup = read_schedule(schedule)?;
        if startup.owner == ServiceOwner::CommandLine {
            cancel_restart = Some(cancel);
            scheduled = startup.process.is_active();
        }
    }
    let prompt = &mut context.stderr;
    let ended = run_listening_for_ctrl_c(async |ctrl_c| {
        // A confirmed stop selects its instance once, even during a restart backoff.
        // Probing and dialing again could stop a listener that arrived in between.
        let answer = if args.confirmation.yes {
            StopAnswer::Confirmed
        } else {
            let endpoint = daemon_endpoint(instance, ctrl_c).await?;
            with_cancellation(ctrl_c, async |cancel| {
                ask_to_stop(endpoint, &args.confirmation, prompt, cancel, scheduled).await
            })
            .await?
        };
        match answer {
            StopAnswer::NotRunning => Ok(Some(DaemonEnd::NotRunning)),
            StopAnswer::Declined => Ok(None),
            StopAnswer::Confirmed => {
                let ended = end_running_daemon(
                    instance,
                    verb,
                    "could not stop the background service",
                    ctrl_c,
                )
                .await?;
                if let Some(cancel) = cancel_restart
                    && (scheduled || ended != DaemonEnd::NotRunning)
                {
                    tokio::task::spawn_blocking(cancel).await??;
                    if scheduled && ended == DaemonEnd::NotRunning {
                        return Ok(Some(DaemonEnd::Exited));
                    }
                }
                Ok(Some(ended))
            }
        }
    })?;
    let Some(ended) = ended else {
        return Ok(ExitCode::Success);
    };
    let run_folder = instance
        .run_folder()
        .context("could not find where the background service records its status")?;
    match report_stop(ended, &run_folder, &mut context.stderr)? {
        StopReport::Done(line) => {
            context.stdout.write_all(line.as_bytes())?;
            context.stdout.flush()?;
            Ok(ExitCode::Success)
        }
        StopReport::CouldNotStop(lines) => {
            context.stderr.write_all(lines.as_bytes())?;
            context.stderr.flush()?;
            Ok(ExitCode::TemporaryFailure)
        }
    }
}

/// What the stop that ended as `ended` says: nothing running reads as such, whatever an earlier
/// stop left in the status file; otherwise the selected run folder's record says whether the stop
/// happened, a torn file's warning written to `stderr`. Fails as that read or the record's process
/// pin fails.
fn report_stop(
    ended: DaemonEnd,
    run_folder: &DaemonRunFolder,
    stderr: &mut impl Write,
) -> anyhow::Result<StopReport> {
    if ended == DaemonEnd::NotRunning {
        return Ok(StopReport::Done(NOT_RUNNING_LINE));
    }
    let failed = match read_status_file_at(run_folder, stderr)? {
        Some(file) => describe_failed_stop(&file, StopRecordReader::Stop)
            .context("could not read whether the background service's stop happened")?,
        None => None,
    };
    Ok(match failed {
        Some(lines) => StopReport::CouldNotStop(lines),
        None => StopReport::Done(STOPPED_LINE),
    })
}

/// Opens one connection to see whether the service answers, reads its sessions typed in a
/// terminal, closes it, then asks. Fails with
/// `ClientError::Canceled` once `cancel` is canceled, on a failed connection unless the
/// listener is absent, and as [`confirm`] does.
async fn ask_to_stop(
    endpoint: DaemonEndpoint,
    args: &ConfirmationArgs,
    prompt: &mut impl Write,
    cancel: &CancellationToken,
    scheduled: bool,
) -> anyhow::Result<StopAnswer> {
    let opened = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(ClientError::Canceled.into()),
        opened = DaemonConnection::connect_or_repairing(endpoint) => opened,
    };
    let count = match opened {
        Err(failure) if failure.is_not_listening() => {
            if !scheduled {
                return Ok(StopAnswer::NotRunning);
            }
            TerminalSessionCount::Unread
        }
        Err(failure) => return Err(failure.into()),
        // Dropped, the repairing link closes; the ending opens its own.
        Ok(OpenedConnection::Repairing(_repairing)) => TerminalSessionCount::NotRead,
        Ok(OpenedConnection::Open(connection)) => {
            let count = read_terminal_sessions(&connection, cancel).await;
            connection.close().await;
            count
        }
    };
    if cancel.is_cancelled() {
        return Err(ClientError::Canceled.into());
    }
    let question = write_stop_question(&count, &LocalNumberFormat::read());
    Ok(if confirm(&question, args, prompt, cancel).await? {
        StopAnswer::Confirmed
    } else {
        StopAnswer::Declined
    })
}

/// Reads the sessions typed in a terminal within [`TERMINAL_SESSION_READ_BOUND`], canceled with
/// `cancel` or once the bound passes. A read that fails or passes its bound is unread, since the
/// stop never waits on its count.
async fn read_terminal_sessions(
    connection: &DaemonConnection,
    cancel: &CancellationToken,
) -> TerminalSessionCount {
    let bound = cancel.child_token();
    let mut listed = pin!(
        connection
            .client()
            .call_until::<ProviderTerminalSessionList>(&EmptyPayload {}, &bound)
    );
    let listed = match timeout(TERMINAL_SESSION_READ_BOUND, &mut listed).await {
        Ok(listed) => Some(listed),
        Err(_elapsed) => {
            bound.cancel();
            // One more poll sends the daemon the cancel; its answer is not waited on.
            listed.now_or_never()
        }
    };
    match listed {
        Some(Ok(sessions)) => TerminalSessionCount::Read(sessions),
        None | Some(Err(_)) => TerminalSessionCount::Unread,
    }
}

/// The stop's question: its sentence, then one line for each provider with sessions typed in a
/// terminal, its count in `numbers`' format and the provider's own name and resume command, or one
/// line saying they could not be counted.
fn write_stop_question(count: &TerminalSessionCount, numbers: &LocalNumberFormat) -> String {
    let count_lines = match count {
        TerminalSessionCount::NotRead => Vec::new(),
        TerminalSessionCount::Unread => vec![COUNT_UNREAD_LINE.to_owned()],
        TerminalSessionCount::Read(listed) => listed
            .providers
            .iter()
            .map(|provider| {
                let sessions = listed
                    .sessions
                    .iter()
                    .filter(|session| session.provider == provider.provider)
                    .count();
                let sessions = u64::try_from(sessions).expect("a count of sessions fits 64 bits");
                let noun = if sessions == 1 { "session" } else { "sessions" };
                format!(
                    "{} {} {noun} in a terminal will disconnect. To use one again, run {} in its \
                     terminal.",
                    numbers.count(sessions),
                    provider.name.as_str(),
                    provider.resume_command.as_str(),
                )
            })
            .collect(),
    };
    std::iter::once(STOP_QUESTION.to_owned())
        .chain(count_lines)
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;
    use sidekicks_client::daemon_ending::DaemonEnd;

    use super::{STOPPED_LINE, StopReport, report_stop};
    use crate::commands::daemon::service_status::write_status_fixture;

    /// Which process a `stopping` record names.
    #[derive(Clone, Copy, Debug)]
    enum RecordedProcess {
        /// This test's own process, which runs.
        Running,
        /// This test's process id with another start, so no process it names runs.
        Ended,
    }

    /// What the status file holds after the ending.
    #[derive(Clone, Copy, Debug)]
    enum StatusFile {
        CannotStop,
        Stopping(RecordedProcess),
    }

    const STILL_CLOSING_THE_SEARCH_INDEX: &str =
        "Couldn't stop · the background service is still closing the search index\n";

    const INTENT_UNSAVED: &str = "Couldn't stop · the background service couldn't save that you \
                                  stopped it, so it may resume your sessions when it starts\n";

    fn stopping_record(process: RecordedProcess) -> String {
        let identity = sidekicks_platforms::process_identity(std::process::id())
            .expect("this process's identity reads")
            .expect("this process runs");
        let mut identity = serde_json::to_value(identity).expect("an identity writes as JSON");
        if let RecordedProcess::Ended = process {
            let start = identity["processStartTime"]
                .as_str()
                .expect("the start is text");
            identity["processStartTime"] = json!(format!("{start}0"));
        }
        json!({
            "stopping": {
                "step": "searchIndex",
                "stopStarted": "2026-11-03T23:00:00.000Z",
                "process": identity,
            }
        })
        .to_string()
    }

    // A stop refused in the file stays failed, but a stalled step only counts as a failure
    // while the same process is still running.
    #[rstest]
    #[case::intent_unsaved(
        StatusFile::CannotStop,
        DaemonEnd::Exited,
        StopReport::CouldNotStop(INTENT_UNSAVED.to_owned())
    )]
    #[case::step_still_running(
        StatusFile::Stopping(RecordedProcess::Running),
        DaemonEnd::ProcessNotFound,
        StopReport::CouldNotStop(STILL_CLOSING_THE_SEARCH_INDEX.to_owned())
    )]
    #[case::step_of_an_ended_process(
        StatusFile::Stopping(RecordedProcess::Ended),
        DaemonEnd::ProcessNotFound,
        StopReport::Done(STOPPED_LINE)
    )]
    fn a_stop_reports_what_the_status_file_says(
        #[case] status_file: StatusFile,
        #[case] ended: DaemonEnd,
        #[case] expected: StopReport,
    ) {
        let folder = tempfile::tempdir().expect("a temporary folder");
        let contents = match status_file {
            StatusFile::CannotStop => r#"{"cannotStop":{"reason":"stopIntent"}}"#.to_owned(),
            StatusFile::Stopping(process) => stopping_record(process),
        };
        let run = write_status_fixture(folder.path(), contents.as_bytes());
        let mut stderr = Vec::new();

        let report = report_stop(ended, &run, &mut stderr).expect("the stop's report reads");

        assert_eq!(report, expected);
        assert_eq!(String::from_utf8(stderr).expect("UTF-8"), "");
    }
}
