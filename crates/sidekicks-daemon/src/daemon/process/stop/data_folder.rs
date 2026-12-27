//! The second step of the daemon's stop: everything that holds a file in the data folder closes
//! within what is left of the drain bound, the folder's lock going last.

use std::time::Duration;

use sidekicks_contracts::daemon::service_status::DaemonStopStep;

use crate::daemon::process::database::close_database_file;
use crate::daemon::process::stop::{DaemonStopFailure, TaskStopFailure, wait_within};
use crate::daemon::process::{DAEMON_STOP_DRAIN_BOUND, DaemonProcess};

/// Closes everything that holds a file in the data folder but its lock, within what is left of the
/// latest stop's drain bound, recorded as one step of a begun stop. Answers each step's failure,
/// every step having run.
pub(in crate::daemon::process) async fn close_data_folder_contents(
    process: &mut DaemonProcess,
) -> Vec<DaemonStopFailure> {
    let mut failures = Vec::new();
    let remaining = || {
        DAEMON_STOP_DRAIN_BOUND.saturating_sub(
            process
                .stop_started
                .map_or(Duration::ZERO, |started| started.elapsed()),
        )
    };
    process
        .stop_record
        .write_step(DaemonStopStep::DataFolderClose)
        .await;
    // A close the work's stop cut is waited out before the database file closes, since its deletes
    // write through the file's writer, and before the lock goes, since the index's files sit in the
    // data folder.
    if let Some(search_index) = process.search_index.take() {
        match wait_within(remaining(), "session search index", search_index.close()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => failures.push(DaemonStopFailure::SearchIndex(error)),
            Err(failure) => failures.push(failure),
        }
    }
    // The session services, with the restart's settle, and the repository services go; the MCP
    // first-observation drain is waited for, ended where it stands past the bound; the database
    // file closes; the crash monitor ends, its exit waited for and its socket removed.
    let mut session = process.session.take();
    let mcp_first_observations = session.as_mut().and_then(|session| {
        // Ended here, since the tracker outlives the session services: the provider port holds it.
        session.mcp_status.end_first_observations();
        session.mcp_first_observations.take()
    });
    // Their pools and writer handles go before the file closes.
    drop(session);
    drop(process.restart_settle.take());
    drop(process.repo.take());
    // Both drains use the database writer. Join even after abort so the profile lock
    // and pipe children cannot outlive the daemon's hold on the folder.
    if let Some(drain) = process.browser_retirement.take() {
        let result = finish_drain("background browser retirement", drain, remaining()).await;
        if let Err(failure) = result.and_then(|saved| saved.map_err(DaemonStopFailure::Browser)) {
            process.has_stop_failed = true;
            failures.push(failure);
        }
    }
    if let Some(drain) = mcp_first_observations
        && let Err(failure) = finish_drain("MCP first-observation drain", drain, remaining()).await
    {
        process.has_stop_failed = true;
        failures.push(failure);
    }
    // Before the file closes, since the marks write through its writer, and before the lock goes,
    // so no capture, pack, fold, sweep, edit copy or command window's copy writes into a folder an
    // erase deletes; cut first, so a spent bound still ends what a cut can end.
    let mut marks_write = None;
    if let Some(turn_capturing) = process.turn_capturing.take() {
        turn_capturing.cut();
        match wait_within(remaining(), "turn captures' end", turn_capturing.finish()).await {
            Ok(queued) => marks_write = Some(queued),
            Err(failure) => {
                failures.push(failure);
                // Past the bound too, since nothing at the next start could tell a lock left in
                // the person's repository from git's own; each is one index copy.
                turn_capturing.wait_for_index_locks().await;
            }
        }
    }
    // Session and gateway readers have let go. An abandoned blocking copy
    // can still own its spool and must finish before the data folder closes.
    if let Some(ingest) = process.ingest.take()
        && let Err(failure) = wait_within(remaining(), "artifact spools", ingest.stop()).await
    {
        failures.push(failure);
    }
    if let Some(database) = process.database.take() {
        failures.extend(
            close_database_file(database, remaining(), process.has_stop_failed)
                .await
                .into_iter()
                .map(DaemonStopFailure::from),
        );
    }
    // After the file's close, which commits the runs' marks or fails them; bound as well, since
    // a close past its bound may leave the write unanswered.
    if let Some(marks_write) = marks_write
        && let Err(failure) =
            wait_within(remaining(), "runs' turn-end marks", marks_write.settle()).await
    {
        failures.push(failure);
    }
    // Before the lock goes, so a start that takes the lock next meets no monitor of this one.
    if let Some(crash_monitor) = process.crash_monitor.take() {
        failures.extend(crash_monitor.end().await);
    }
    failures
}

async fn finish_drain<T>(
    task: &'static str,
    mut drain: tokio::task::JoinHandle<T>,
    remaining: Duration,
) -> Result<T, DaemonStopFailure> {
    let ended = match tokio::time::timeout(remaining, &mut drain).await {
        Ok(ended) => ended,
        Err(_elapsed) => {
            drain.abort();
            drain.await
        }
    };
    ended.map_err(|error| TaskStopFailure { task, error }.into())
}
