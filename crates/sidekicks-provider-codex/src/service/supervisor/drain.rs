//! The drains of the lasting Codex services another holds the home's link in place of, one per
//! record across every service of a driver: Codex is asked once to drain, its own graceful end,
//! and a possible delivery marks the record draining, so no start joins it, points
//! the link at it or asks it again; one task then waits for its end with no thread while it
//! finishes its running replies. A start holding the folder lock may finish cleanup after exit.
//! Retirement waits for cleanup too. The daemon's stop calls off pending drains and leaves
//! the marked records for its next start, which waits on them again.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use sidekicks_platforms::ProcessRecord;
use sidekicks_provider::driver::daemon_stop::run_until;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::service::process::LastingCodexService;
use crate::service::record::{LastingServiceRecordFile, LockedServiceRecord};
use crate::service::supervisor::runner::report_stop_failed;
use crate::service::supervisor::start::kept_records::{lock_record, retire_drained_service};

/// How a drain ended, as its one waiting task tells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LastingServiceDrainEnd {
    /// The leader exited. A start holding the folder lock must finish cleanup before launching.
    Exited,
    /// The service and its survivors ended and its record is retired.
    Ended,
    /// The daemon's stop called the wait off; the service drains on by itself.
    CalledOff,
    /// The wait failed, which was reported.
    Failed,
}

/// The end of one drain as it comes: `None` while the service still drains.
pub(crate) type LastingServiceDrainWatch = watch::Receiver<Option<LastingServiceDrainEnd>>;

// A record path can be reused as soon as its first process exits, before the old
// wait completes its cleanup.
type DrainKey = (LastingServiceRecordFile, ProcessRecord);
type DrainsUnderWay = Arc<Mutex<HashMap<DrainKey, LastingServiceDrainWatch>>>;

/// The drains under way of one driver's lasting services, one per process and record, and the one
/// call-off the registry's shutdown makes.
#[derive(Clone, Default)]
pub(crate) struct LastingServiceDrains {
    under_way: DrainsUnderWay,
    call_off: CancellationToken,
}

impl LastingServiceDrains {
    /// Calls off the wait of every drain, those begun later included: each service drains on by
    /// itself, and its marked record stays for the next daemon's start.
    pub(crate) fn call_off(&self) {
        self.call_off.cancel();
    }

    /// Shares one wait for this recorded process. Starts a drain under the folder lock,
    /// unless the service was already asked. Fails on preparation or record errors.
    pub(super) async fn drain(
        &self,
        locked: &Arc<LockedServiceRecord>,
        lasting: Arc<LastingCodexService>,
    ) -> io::Result<LastingServiceDrainWatch> {
        let key = (locked.file().clone(), lasting.record().clone());
        if let Some(end) = self.lock().get(&key) {
            return Ok(end.clone());
        }
        // An earlier cleanup may already have removed the exited process's record.
        if !lasting.has_ended().await? {
            lasting.ask_to_drain(locked, None).await?;
        }
        let (told, end) = watch::channel(None);
        self.lock().insert(key.clone(), end.clone());
        tokio::spawn(wait_for_drained_end(
            lasting,
            key,
            told,
            Arc::clone(&self.under_way),
            self.call_off.clone(),
        ));
        Ok(end)
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<DrainKey, LastingServiceDrainWatch>> {
        lock(&self.under_way)
    }
}

/// Drains `lasting`, whose record `record_file` keeps, as a replaced service's stop, its control
/// socket taken from the record: the drain begun under the folder's lock, by `deadline` where the
/// daemon's stop gives one, then its end awaited with the lock let go of. Returns false only
/// when daemon shutdown calls off an established drain. Fails on a lock, delivery or wait error.
pub(super) async fn drain_lasting_service(
    drains: &LastingServiceDrains,
    lasting: Arc<LastingCodexService>,
    record_file: LastingServiceRecordFile,
    deadline: Option<Instant>,
) -> io::Result<bool> {
    let begun = async {
        let locked = tokio::task::spawn_blocking(move || record_file.lock())
            .await
            .map_err(io::Error::other)??;
        drains.drain(&Arc::new(locked), lasting).await
    };
    let end = run_until(deadline, begun)
        .await
        .map_err(|cut| io::Error::new(io::ErrorKind::TimedOut, cut))??;
    finish_drain(end).await
}

/// Waits without the folder lock for the original service and its cleanup.
/// Returns false if shutdown stopped tracking the drain, or fails on a lost receipt.
pub(super) async fn finish_drain(mut end: LastingServiceDrainWatch) -> io::Result<bool> {
    let finished = end
        .wait_for(|state| !matches!(state, None | Some(LastingServiceDrainEnd::Exited)))
        .await;
    match finished.as_deref() {
        Ok(Some(LastingServiceDrainEnd::Ended)) => Ok(true),
        Ok(Some(LastingServiceDrainEnd::CalledOff)) => Ok(false),
        _ => Err(io::Error::other(
            "The Codex service's retirement could not be confirmed.",
        )),
    }
}

// Signal exit before taking the folder lock. A start waiting for that socket may hold it.
// Whichever task gets there first cleans the original record under the lock.
async fn wait_for_drained_end(
    lasting: Arc<LastingCodexService>,
    key: DrainKey,
    told: watch::Sender<Option<LastingServiceDrainEnd>>,
    under_way: DrainsUnderWay,
    call_off: CancellationToken,
) {
    let end = tokio::select! {
        biased;
        () = call_off.cancelled() => LastingServiceDrainEnd::CalledOff,
        waited = lasting.wait_for_end() => match waited {
            Err(error) => {
                report_stop_failed(error);
                LastingServiceDrainEnd::Failed
            }
            Ok(()) => {
                told.send_replace(Some(LastingServiceDrainEnd::Exited));
                let retired = async {
                    let locked = lock_record(key.0.clone()).await?;
                    retire_drained_service(&locked, &key.1).await
                };
                match retired.await {
                    Ok(()) => LastingServiceDrainEnd::Ended,
                    Err(failure) => {
                        report_stop_failed(io::Error::other(failure.error));
                        LastingServiceDrainEnd::Failed
                    }
                }
            }
        },
    };
    lock(&under_way).remove(&key);
    told.send_replace(Some(end));
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::{Child, Stdio};
    use std::sync::Arc;

    use sidekicks_platforms::{
        CAN_SIGNAL_A_STOP, POSIX_SHELL, pin_child_process, shell_line_command,
    };

    use super::LastingServiceDrains;
    use crate::service::process::{LastingCodexService, repin_lasting_codex_service};
    use crate::service::record::{
        LastingServiceRecord, LastingServiceRecordFile, LockedServiceRecord,
    };

    // A shell standing in for a lasting service that keeps running past a hang-up, its record kept
    // in `folder` under the held lock answered with it.
    fn start_recorded_shell(
        folder: &Path,
    ) -> (Child, Arc<LockedServiceRecord>, LastingCodexService) {
        let child = shell_line_command(Path::new(POSIX_SHELL), "trap '' HUP; read never")
            .into_std()
            .stdin(Stdio::piped())
            .spawn()
            .expect("the shell starts");
        let process = pin_child_process(child.id())
            .expect("the shell pins")
            .record()
            .expect("the record reads")
            .expect("the shell runs");
        let record_file =
            LastingServiceRecordFile::of_socket(folder, folder, &folder.join("codex.sock"))
                .expect("the record file is named");
        let locked = Arc::new(record_file.lock().expect("the records lock"));
        locked
            .write(&LastingServiceRecord::launched(
                process.clone(),
                folder.join("codex.sock"),
                None,
            ))
            .expect("the record is kept");
        let lasting = repin_lasting_codex_service(process)
            .expect("the process table reads")
            .expect("the shell runs");
        (child, locked, lasting)
    }

    // Fails when the record is marked draining before the ask is delivered, here to a service
    // already gone, which leaves a service no one asked marked, so no later start asks it, joins
    // it or points the home's link at it.
    #[tokio::test]
    async fn a_drain_whose_ask_was_not_delivered_leaves_the_record_unmarked() {
        if !CAN_SIGNAL_A_STOP {
            return;
        }
        let folder = tempfile::tempdir().expect("a scratch folder is made");
        let (mut child, locked, lasting) = start_recorded_shell(folder.path());
        child.kill().expect("the test ends its own child");
        child.wait().expect("the shell is reaped");
        let drains = LastingServiceDrains::default();

        let drained = drains.drain(&locked, Arc::new(lasting)).await;
        // The removal after the end waits for the lock the test still holds.
        let kept = locked.read().expect("the record reads");
        drop(locked);

        assert!(drained.is_ok(), "{:?}", drained.err());
        assert!(
            kept.is_some_and(|kept| !kept.is_draining),
            "the record was marked though the ask was never delivered"
        );
    }
}
