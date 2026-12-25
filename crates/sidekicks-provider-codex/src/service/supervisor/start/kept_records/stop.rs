//! The stop of the lasting services the records under the daemon's data folder still keep. A
//! daemon stop that ends work in flight stops every service a record keeps that none of its live
//! services holds. The erase of the daemon's data, with no daemon running, ends every service a
//! record names, a draining one too, and answers every failure rather than logging it.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::join_all;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::account::credential_home::{check_managed_home, home_path};
use sidekicks_provider::driver::daemon_stop::run_until;
use sidekicks_std::file::real_location::real_location;
use tokio::time::Instant;

use super::{
    RunningRecord, end_recorded_service, lock_record, on_record, read_kept_records,
    read_record_untouched, record_read_failed, repin_kept_records, retire_former_service,
};
use crate::service::record::{
    LastingServiceRecordFile, LockedServiceRecord, one_recorded_file_per_folder,
};
use crate::service::registry::{home_socket_path, switching_home};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::drain::{LastingServiceDrains, finish_drain};
use crate::service::supervisor::runner::{SERVICE_STOP_GRACE, stop_grace_by};
use crate::service::supervisor::start::{StartFailure, start_failed};
use crate::session::errors::CodexError;

// Read the retained records of a managed account or the shared switching
// home. A deleted folder can still have records under the daemon's data.
async fn retained_services(
    data: &Path,
    account: Option<ProviderAccountId>,
) -> Result<Vec<RunningRecord>, StartFailure> {
    let data = data.to_owned();
    let (socket, locked) = tokio::task::spawn_blocking(move || {
        let (home, resolved) = if let Some(account) = account {
            let home = home_path(&data, &account);
            check_managed_home(&data, &account, &home, Some(&crate::DESCRIPTOR))?;
            let resolved = real_location(&home)?;
            (home, resolved)
        } else {
            let home = switching_home(&data);
            let resolved = real_location(&home)?;
            if resolved != switching_home(&real_location(&data)?) {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
            (home, resolved)
        };
        let socket = home_socket_path(&home);
        let file = LastingServiceRecordFile::on_resolved_home(&data, &resolved, &socket)?;
        Ok::<_, io::Error>((socket, file.lock_existing()?))
    })
    .await
    .map_err(io::Error::other)
    .and_then(|result| result)
    .map_err(|error| start_failed("The Codex account home could not be checked.", error))?;
    let Some(locked) = locked else {
        return Ok(Vec::new());
    };
    let mut records = Vec::new();
    for (held, read) in read_kept_records(&Arc::new(locked)).await? {
        if let Some(record) = read.map_err(record_read_failed)? {
            if record.home_socket != socket {
                return Err(start_failed(
                    "The Codex service record does not belong to this home.",
                    io::Error::from(io::ErrorKind::InvalidData),
                ));
            }
            records.push((held, record));
        }
    }
    let (running, ended) = repin_kept_records(records).await?;
    for (held, record) in ended {
        retire_former_service(&held, record).await?;
    }
    Ok(running)
}

/// Drain verified services on the withdrawn account's own home. A timeout
/// leaves the drain under supervision. A shared listener must be proven to
/// serve another account before removal can finish. Fail without signaling
/// that listener when ownership or its current login cannot be verified.
pub(crate) async fn confirm_account_stop(
    data: &Path,
    account: &ProviderAccountId,
    drains: &LastingServiceDrains,
    switching: impl FnOnce() -> Vec<Arc<CodexService>>,
) -> Result<(), CodexError> {
    let checked = async {
        let running = retained_services(data, Some(account.clone())).await?;
        let mut endings = Vec::new();
        for mut service in running {
            if !service.record.is_replaced {
                service.record.is_replaced = true;
                on_record(&service.locked, move |held| held.write(&service.record))
                    .await
                    .map_err(|error| {
                        start_failed("The retained Codex service could not be withdrawn.", error)
                    })?;
            }
            let end = drains
                .drain(&service.locked, Arc::new(service.lasting))
                .await
                .map_err(|error| {
                    start_failed("The retained Codex service could not drain.", error)
                })?;
            endings.push(end);
        }
        // Every record held the same lock. The cleanup tasks now need it themselves.
        let wait = join_all(endings.into_iter().map(finish_drain));
        let finished = tokio::time::timeout(SERVICE_STOP_GRACE, wait)
            .await
            .map_err(|error| start_failed("A retained Codex service is still draining.", error))?;
        for end in finished {
            if !end.map_err(|error| start_failed("A retained Codex service did not end.", error))? {
                return Err(start_failed(
                    "The daemon stopped waiting for a retained Codex service.",
                    io::Error::from(io::ErrorKind::Interrupted),
                ));
            }
        }
        // The switching records have no payer. Keep their lock until the
        // registered supervisor confirms the exact process and current login.
        let shared = retained_services(data, None).await?;
        let current = switching();
        for running in shared {
            if !current.iter().any(|service| {
                let Ok(dial) = service.connection() else {
                    return false;
                };
                service.owns_record(running.locked.file(), &running.record.process)
                    // A payer shared by distinct supervisors cannot identify
                    // which credentials this specific listener actually received.
                    && !current.iter().any(|other| {
                        other.id() != service.id()
                            && Arc::ptr_eq(
                                &other.dependencies().switching,
                                &service.dependencies().switching,
                            )
                    })
                    && service.provider_account_id().is_some_and(|id| &id != account)
                    && service.connection().is_ok_and(|live| Arc::ptr_eq(&live, &dial))
                    && !dial.is_closed()
            }) {
                return Err(start_failed(
                    "The retained Codex service's account is not confirmed.",
                    io::Error::from(io::ErrorKind::WouldBlock),
                ));
            }
        }
        Ok(())
    };
    checked.await.map_err(|failure| failure.error)
}

/// Which stop ends the lasting services the records under the data folder still keep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeptServicesStop {
    /// The daemon's own stop, which ends by `deadline`: each service's grace is what is left of
    /// it, one draining is left to its drain, its record kept for the next start, a service that
    /// cannot be stopped keeps its record for the next start, including at the deadline.
    DaemonStop {
        /// When the daemon's stop runs out.
        deadline: Instant,
    },
    /// The erase of the daemon's data, which deletes every record: every service a record names
    /// is ended, a draining one too, and every failure is answered.
    Erase,
}

/// Stops every lasting service a record under `data_folder` still keeps: for the daemon's stop,
/// beside its own services' stops, and for the erase, with no daemon running. A process
/// still owned by a live supervisor under this exact record and process identity
/// is left to that supervisor, checked under the folder lock. One a former daemon
/// kept is stopped and its record removed, what an ended one left is ended, and one draining is
/// left to its drain under [`KeptServicesStop::DaemonStop`] and stopped under
/// [`KeptServicesStop::Erase`]. All are stopped together, so the stop takes one grace whatever the
/// count. Under the daemon's stop the whole stop ends by its deadline, one failure answered for
/// what was still running there, and every record not yet removed stays for the next start's
/// retire. Answers every failure of the listing, a folder's lock or listing, and a record's read,
/// re-pin or removal, and under the erase every stop's and every end's too; empty when nothing
/// failed.
pub(crate) async fn stop_kept_services(
    data_folder: PathBuf,
    stop: KeptServicesStop,
    live_services: &[Arc<CodexService>],
) -> Vec<CodexError> {
    let deadline = match stop {
        KeptServicesStop::DaemonStop { deadline } => Some(deadline),
        KeptServicesStop::Erase => None,
    };
    run_until(
        deadline,
        stop_every_kept_service(data_folder, stop, live_services),
    )
    .await
    .unwrap_or_else(|cut| {
        vec![
            start_failed(
                "The Codex services kept in records were still stopping when the daemon's \
                     stop ran out.",
                io::Error::new(io::ErrorKind::TimedOut, cut),
            )
            .error,
        ]
    })
}

// Stops every lasting service a record under `data_folder` still keeps but the ones
// `live_services` name, all folders together, as `stop_kept_services` does, with no bound of its
// own.
async fn stop_every_kept_service(
    data_folder: PathBuf,
    stop: KeptServicesStop,
    live_services: &[Arc<CodexService>],
) -> Vec<CodexError> {
    let listed = tokio::task::spawn_blocking(move || one_recorded_file_per_folder(&data_folder))
        .await
        .map_err(io::Error::other)
        .and_then(|listed| listed);
    let files = match listed {
        Ok(files) => files,
        Err(error) => {
            return vec![
                start_failed("The Codex services' records could not be listed.", error).error,
            ];
        }
    };
    join_all(
        files
            .into_iter()
            .map(|file| stop_folder_kept_services(file, stop, live_services)),
    )
    .await
    .into_iter()
    .flatten()
    .collect()
}

// Stops every service the records of `file`'s Codex folder keep but the ones `live_services`
// name, all together under the one hold of the folder's lock, so no retire waits on another's
// hold; answers each record's failures, or the lock's or the listing's failure.
async fn stop_folder_kept_services(
    file: LastingServiceRecordFile,
    stop: KeptServicesStop,
    live_services: &[Arc<CodexService>],
) -> Vec<CodexError> {
    let held = async {
        let locked = lock_record(file).await?;
        let others = on_record(&locked, LockedServiceRecord::others)
            .await
            .map_err(|error| {
                start_failed("The Codex services' records could not be listed.", error)
            })?;
        Ok::<_, StartFailure>(
            std::iter::once(locked)
                .chain(others.into_iter().map(Arc::new))
                .collect::<Vec<_>>(),
        )
    }
    .await;
    let records = match held {
        Ok(records) => records,
        Err(failure) => return vec![failure.error],
    };
    join_all(
        records
            .iter()
            .map(|locked| stop_kept_record(locked, stop, live_services)),
    )
    .await
    .into_iter()
    .flatten()
    .collect()
}

// Stops the service the record `locked` holds still keeps, through the one end a start's retire
// takes; answers its failures as `stop` answers them.
async fn stop_kept_record(
    locked: &Arc<LockedServiceRecord>,
    stop: KeptServicesStop,
    live_services: &[Arc<CodexService>],
) -> Vec<CodexError> {
    let record = match read_record_untouched(locked).await {
        Ok(Some(record)) => record,
        Ok(None) => return Vec::new(),
        Err(failure) => return vec![failure.error],
    };
    // A launch publishes before its write. A join keeps this same lock until
    // it is adopted or gives the record back, even on a failed login.
    if live_services
        .iter()
        .any(|service| service.owns_record(locked.file(), &record.process))
    {
        return Vec::new();
    }
    let grace = match stop {
        KeptServicesStop::DaemonStop { deadline } => stop_grace_by(deadline),
        KeptServicesStop::Erase => SERVICE_STOP_GRACE,
    };
    let ended = end_recorded_service(
        locked,
        record,
        grace,
        matches!(stop, KeptServicesStop::Erase),
    )
    .await;
    match stop {
        KeptServicesStop::DaemonStop { .. } => ended
            .reported()
            .err()
            .map(|failure| failure.error)
            .into_iter()
            .collect(),
        KeptServicesStop::Erase => ended.into_failures().collect(),
    }
}

/// Reports a kept service the daemon's stop could not stop, which then runs on in its record.
pub(crate) fn report_kept_service_unstopped(error: &(dyn std::error::Error + 'static)) {
    tracing::warn!(
        error,
        "a Codex service a former daemon kept could not be stopped; it runs on in its record"
    );
}
