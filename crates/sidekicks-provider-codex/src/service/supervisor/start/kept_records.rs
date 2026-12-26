//! What a lasting service's start does with the records lasting services left on its Codex
//! folder, all read under the folder's one lock: a service still running is found again by its
//! record, and one gone has what it left ended and its record removed, so a fresh start leaves no
//! tree of a former one running. A start joins only a running service neither draining nor
//! replaced by one started beside it, the home's own first. A terminal service's first start
//! joins the running service that holds the home's link, or with none, points the link under
//! Codex's start lock at one it may join, and drains every other; a later start reads only its
//! own. With nothing joined, a drain on the home's own socket is launched beside where the home's
//! path is a link, and waited for where it is the socket itself. Ending the turns a restart kept
//! only reads where a kept service listens; the stop of what the records keep is [`stop`]. A
//! damaged record naming a live process is recovered as non-joinable. Its drain state is
//! preserved so no start sends a second request after an uncertain delivery.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sidekicks_platforms::{CAN_LINK_A_SOCKET, ProcessRecord};
use sidekicks_std::missing_entry::MissingEntry;
use tokio::time::Instant;

use crate::service::process::{
    CodexListener, LastingCodexService, codex_lasting_service_environment_entry,
    repin_lasting_codex_service,
};
use crate::service::record::{
    KeptLaunchTelemetry, LastingServiceRecord, LastingServiceRecordFile, LockedServiceRecord,
    UnreadableServiceRecord,
};
use crate::service::registry::home_socket_path;
use crate::service::socket_link::{
    clear_draining_socket_link, clear_ended_socket_link, is_listening, link_target,
    restore_socket_link,
};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::drain::{LastingServiceDrainEnd, LastingServiceDrainWatch};
use crate::service::supervisor::own_record::retire_last_process_record;
use crate::service::supervisor::runner::SERVICE_STOP_GRACE;
use crate::service::supervisor::start::unreadable_record::{
    settle_record_read, settle_unreadable_record,
};
use crate::service::supervisor::start::{StartFailure, start_failed, take_start_lock};
use crate::session::errors::CodexError;

pub(crate) mod stop;

/// One record kept for the folder, held under the folder's lock, with what it keeps.
pub(super) type KeptRecord = (Arc<LockedServiceRecord>, LastingServiceRecord);

/// One record file kept for the folder, held under the folder's lock, with what its read answered.
pub(super) type KeptRead = (
    Arc<LockedServiceRecord>,
    io::Result<Option<LastingServiceRecord>>,
);

/// What a home service's start does once it settled the folder's records.
pub(super) enum KeptRecordsOutcome {
    /// It joins a former daemon's running service, held by `joining`.
    Join {
        /// The service, boxed as the larger arm by far.
        lasting: Box<LastingCodexService>,
        /// The token and tag its record keeps for its exports, which the join admits again.
        telemetry: Option<KeptLaunchTelemetry>,
        /// The record lock carried through the join until adoption or withdrawal.
        joining: Arc<LockedServiceRecord>,
        /// Where its record says its socket really is, which the join dials.
        physical_socket: PathBuf,
    },
    /// No former service is joined, and none holds the home's own socket: the start goes on to
    /// the folder's socket.
    LaunchOnHome,
    /// No former service is joined, and one draining holds the home's own socket until it ends:
    /// the start launches beside it on a socket of its own and moves the home's link there.
    LaunchBeside,
}

/// A kept record whose service still runs.
pub(super) struct RunningRecord {
    /// The record, held under the folder's lock.
    pub(super) locked: Arc<LockedServiceRecord>,
    /// What it keeps.
    pub(super) record: LastingServiceRecord,
    /// The service it names, re-pinned.
    pub(super) lasting: LastingCodexService,
}

// The record's outcome and any further failures that occurred during cleanup.
struct KeptRecordEnd {
    unended: Vec<CodexError>,
    settled: Result<(), StartFailure>,
}

/// A service a record of a home keeps running: the daemon's own, or one a former daemon kept,
/// draining or not.
pub(crate) struct RunningKeptService {
    /// The recorded identity used to match the current service and observe its end.
    pub(crate) process: ProcessRecord,
    /// The pin retained across the dial after the record lock is released.
    pub(crate) listener: CodexListener,
    /// Where its record says its socket really is; `None` until it answered on one.
    pub(crate) physical_socket: Option<PathBuf>,
}

/// A running record a start drained: its file, where its socket really is, and its drain's end.
pub(super) struct DrainedRecord {
    /// The specific service asked to drain.
    pub(super) process: ProcessRecord,
    /// The record's file.
    pub(super) record_file: LastingServiceRecordFile,
    /// Where its record says its socket really is.
    pub(super) physical_socket: Option<PathBuf>,
    /// The drain's end.
    pub(super) end: LastingServiceDrainWatch,
}

/// Takes the lock of the folder's records for `record_file` on the blocking pool. Fails as the
/// lock does.
pub(in super::super) async fn lock_record(
    record_file: LastingServiceRecordFile,
) -> Result<Arc<LockedServiceRecord>, StartFailure> {
    tokio::task::spawn_blocking(move || record_file.lock())
        .await
        .map_err(io::Error::other)
        .and_then(|locked| locked)
        .map(Arc::new)
        .map_err(|error| start_failed("The Codex service's record could not be locked.", error))
}

/// Runs `access` on the held record on the blocking pool, since each reads or writes a file.
pub(in super::super) async fn on_record<Answer: Send + 'static>(
    locked: &Arc<LockedServiceRecord>,
    access: impl FnOnce(&LockedServiceRecord) -> io::Result<Answer> + Send + 'static,
) -> io::Result<Answer> {
    let locked = Arc::clone(locked);
    tokio::task::spawn_blocking(move || access(&locked))
        .await
        .map_err(io::Error::other)?
}

/// The lasting service `record` names while it still runs, read from the process table on the
/// blocking pool; `None` once it has ended. Fails when the process table cannot be read.
pub(super) async fn repin(
    record: ProcessRecord,
) -> Result<Option<LastingCodexService>, StartFailure> {
    tokio::task::spawn_blocking(move || repin_lasting_codex_service(record))
        .await
        .map_err(io::Error::other)
        .and_then(|repinned| repinned)
        .map_err(|error| start_failed("The Codex service could not be found again.", error))
}

impl KeptRecordEnd {
    // An end that stopped nothing: the record's outcome alone.
    fn settled_only(settled: Result<(), StartFailure>) -> Self {
        Self {
            unended: Vec::new(),
            settled,
        }
    }

    // A start and the daemon's stop log additional failures and return the record's outcome.
    fn reported(self) -> Result<(), StartFailure> {
        for error in &self.unended {
            tracing::warn!(
                error = error as &(dyn std::error::Error + 'static),
                "a former Codex service, or what it left running, could not be ended"
            );
        }
        self.settled
    }

    // Every failure the end met, for a caller that answers each.
    fn into_failures(self) -> impl Iterator<Item = CodexError> {
        self.unended
            .into_iter()
            .chain(self.settled.err().map(|failure| failure.error))
    }
}

/// Retire this drain only while its original process still owns the record. A waiting
/// start may already have finished cleanup under the same lock. Fails on read or cleanup.
pub(in super::super) async fn retire_drained_service(
    locked: &Arc<LockedServiceRecord>,
    process: &ProcessRecord,
) -> Result<(), StartFailure> {
    if let Some(record) = on_record(locked, LockedServiceRecord::read)
        .await
        .map_err(record_read_failed)?
        .filter(|record| &record.process == process)
    {
        retire_former_service(locked, record).await?;
    }
    Ok(())
}

/// Lets go of a former lasting service its record no longer pins: ends what it left running and
/// takes the home's link off its socket, then removes the record, so the fresh start that follows
/// leaves no tree of the former one running. Logs link failures. Fails and keeps the record
/// when a survivor could not be ended or the record cannot be removed.
pub(super) async fn retire_former_service(
    locked: &Arc<LockedServiceRecord>,
    record: LastingServiceRecord,
) -> Result<(), StartFailure> {
    end_former_service(locked, record).await.reported()
}

// Ends what the former service `record` names left running and takes the home's link off its
// socket, then removes its record held under `locked`.
async fn end_former_service(
    locked: &Arc<LockedServiceRecord>,
    record: LastingServiceRecord,
) -> KeptRecordEnd {
    const LEFT_RUNNING: &str = "What a former Codex service left running could not be ended.";
    let entry = codex_lasting_service_environment_entry();
    let process = record.process.clone();
    let ended = on_record(locked, move |_| process.end_survivors(&entry)).await;
    let mut unended: Vec<CodexError> = match ended {
        Ok(end) => end
            .unended
            .into_iter()
            .map(|process| start_failed(LEFT_RUNNING, process).error)
            .collect(),
        Err(error) => vec![start_failed(LEFT_RUNNING, error).error],
    };
    if let Some(error) = unended.pop() {
        return KeptRecordEnd {
            unended,
            settled: Err(StartFailure::from(error)),
        };
    }
    let unended = clear_home_link(&record).await.into_iter().collect();
    let settled = on_record(locked, move |held| held.remove_if_naming(&record.process))
        .await
        .map_err(|error| start_failed("The Codex service's record could not be removed.", error));
    KeptRecordEnd { unended, settled }
}

// Takes the home's link off the socket where `record`'s ended service really listened, while the
// link still names it, so a plain `codex` finds the home's socket free; answers why it could not.
async fn clear_home_link(record: &LastingServiceRecord) -> Option<CodexError> {
    let socket = record.physical_socket.as_deref()?;
    clear_ended_socket_link(&record.home_socket, socket)
        .await
        .err()
        .map(|error| {
            start_failed(
                "The Codex folder's socket link could not be taken off an ended service.",
                error,
            )
            .error
        })
}

/// Retires the record `locked` holds, when one is kept: the service it names is stopped where it
/// still runs, or what it left is ended where it is gone. One draining is left to its drain.
/// Fails as the read, re-pin, stop or removal does, preserving a failed stop's record.
pub(in super::super) async fn retire_kept_record(
    locked: &Arc<LockedServiceRecord>,
    expected: Option<&ProcessRecord>,
) -> Result<(), StartFailure> {
    let Some(record) = read_record_untouched(locked).await? else {
        return Ok(());
    };
    if expected != Some(&record.process) {
        return Err(start_failed(
            "The Codex service's record changed before it could be retired.",
            io::Error::from(io::ErrorKind::AlreadyExists),
        ));
    }
    end_recorded_service(locked, record, SERVICE_STOP_GRACE, false)
        .await
        .reported()
}

// The one end of the service `record`, held under `locked`, names: stopped within `grace` over
// its own recorded socket, or what it left ended where it is gone, the home's link
// taken off its socket and its record removed only after a confirmed end.
// one draining is left to its drain, which removes its record, unless `ends_draining`.
async fn end_recorded_service(
    locked: &Arc<LockedServiceRecord>,
    record: LastingServiceRecord,
    grace: Duration,
    ends_draining: bool,
) -> KeptRecordEnd {
    let lasting = match repin(record.process.clone()).await {
        Ok(Some(lasting)) => lasting,
        Ok(None) => return end_former_service(locked, record).await,
        Err(failure) => return KeptRecordEnd::settled_only(Err(failure)),
    };
    if record.is_draining && !ends_draining {
        return KeptRecordEnd::settled_only(Ok(()));
    }
    if let Err(error) = lasting.stop(grace, locked).await {
        return KeptRecordEnd::settled_only(Err(start_failed(
            "A former Codex service could not be stopped.",
            error,
        )));
    }
    KeptRecordEnd {
        unended: clear_home_link(&record).await.into_iter().collect(),
        settled: remove_record(locked).await,
    }
}

/// Removes the record `locked` holds. Fails as the removal does.
pub(super) async fn remove_record(locked: &Arc<LockedServiceRecord>) -> Result<(), StartFailure> {
    on_record(locked, LockedServiceRecord::remove)
        .await
        .map_err(|error| start_failed("The Codex service's record could not be removed.", error))
}

/// Every service the records of the Codex folder `codex_home` keep running, under `data_folder`,
/// read under the folder's lock: the home socket's record first, then every other, draining or
/// replaced ones included, none for a Codex folder that is not there. The read touches nothing
/// and makes no records' folder where none is. Fails as a record's name, lock or read, a record
/// that does not read too, or the process table's read, does.
pub(crate) async fn read_running_kept_services(
    data_folder: &Path,
    codex_home: &Path,
) -> Result<Vec<RunningKeptService>, CodexError> {
    let read = async {
        let Some(locked) = lock_existing_home_record(data_folder, codex_home).await? else {
            return Ok(Vec::new());
        };
        let kept = read_kept_records(&Arc::new(locked))
            .await?
            .into_iter()
            .filter_map(|(locked, read)| match read {
                Ok(record) => record.map(|record| Ok((locked, record))),
                Err(error) => Some(Err(record_read_failed(error))),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (running, _ended) = repin_kept_records(kept).await?;
        Ok::<_, StartFailure>(
            running
                .into_iter()
                .map(|running| RunningKeptService {
                    process: running.record.process,
                    listener: running.lasting.listener(),
                    physical_socket: running.record.physical_socket,
                })
                .collect(),
        )
    };
    read.await.map_err(|failure| failure.error)
}

/// Retires each record of the Codex folder `codex_home`, under `data_folder`, whose service ended,
/// read under the folder's lock, and answers whether a running service a start may join is left,
/// as [`find_joinable`] finds one. Touches no running service, nor a record that does not read,
/// which the folder's next start settles, and makes no records' folder where none is; a Codex
/// folder that is not there keeps none. Fails as a record's name, lock, read, re-pin or retire
/// fails.
pub(crate) async fn retire_ended_kept_services(
    data_folder: &Path,
    codex_home: &Path,
) -> Result<bool, CodexError> {
    let settle = async {
        let Some(locked) = lock_existing_home_record(data_folder, codex_home).await? else {
            return Ok(false);
        };
        let locked = Arc::new(locked);
        let readable = read_kept_records(&locked)
            .await?
            .into_iter()
            .filter_map(|(locked, read)| match read {
                Ok(record) => record.map(|record| Ok((locked, record))),
                Err(error) if UnreadableServiceRecord::is_cause_of(&error) => None,
                Err(error) => Some(Err(record_read_failed(error))),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (running, ended) = repin_kept_records(readable).await?;
        for (ended_locked, record) in ended {
            retire_former_service(&ended_locked, record).await?;
        }
        Ok::<_, StartFailure>(find_joinable(&running, locked.file()).is_some())
    };
    settle.await.map_err(|failure| failure.error)
}

// The lock of the records of the Codex folder `codex_home` under `data_folder`, on its home
// socket's record, if that folder exists. Fails as the name or lock does.
async fn lock_existing_home_record(
    data_folder: &Path,
    codex_home: &Path,
) -> Result<Option<LockedServiceRecord>, StartFailure> {
    let data = data_folder.to_owned();
    let home = codex_home.to_owned();
    tokio::task::spawn_blocking(move || {
        let file = LastingServiceRecordFile::of_socket(&data, &home, &home_socket_path(&home))
            .none_if_missing()?;
        match file {
            Some(file) => file.lock_existing(),
            None => Ok(None),
        }
    })
    .await
    .map_err(io::Error::other)
    .and_then(|locked| locked)
    .map_err(|error| start_failed("The Codex service's record could not be locked.", error))
}

/// The read of every record file kept for the folder's services under the start's own hold
/// `own`: its own first, then every other, each under the same hold. Fails as the folder's listing
/// fails.
pub(super) async fn read_kept_records(
    own: &Arc<LockedServiceRecord>,
) -> Result<Vec<KeptRead>, StartFailure> {
    let held = Arc::clone(own);
    tokio::task::spawn_blocking(move || {
        let mut reads = vec![(Arc::clone(&held), held.read())];
        for other in held.others()? {
            let read = other.read();
            reads.push((Arc::new(other), read));
        }
        Ok::<_, io::Error>(reads)
    })
    .await
    .map_err(io::Error::other)
    .and_then(|reads| reads)
    .map_err(|error| start_failed("The Codex services' records could not be read.", error))
}

/// The record `locked` holds, including a recovered service still draining.
/// Fails as the read does, and as the settle does.
pub(super) async fn read_record(
    locked: &Arc<LockedServiceRecord>,
) -> Result<Option<LastingServiceRecord>, StartFailure> {
    let read = on_record(locked, LockedServiceRecord::read).await;
    settle_record_read(locked, read).await
}

// The record `locked` holds, `None` when none is kept, read touching nothing. Fails as the read
// does, for a record that does not read too.
async fn read_record_untouched(
    locked: &Arc<LockedServiceRecord>,
) -> Result<Option<LastingServiceRecord>, StartFailure> {
    on_record(locked, LockedServiceRecord::read)
        .await
        .map_err(record_read_failed)
}

/// The failure of a record's read that `error` ended.
pub(super) fn record_read_failed(error: io::Error) -> StartFailure {
    start_failed("The Codex service's record could not be read.", error)
}

// The socket a running record must be recorded on to hold the home's link, whose target is
// `link_target`: that target, or where the system holds no link, `home_socket` itself, which is
// then the socket the one service on it binds.
fn find_holder_socket(
    link_target: Option<PathBuf>,
    home_socket: &Path,
    can_link_a_socket: bool,
) -> Option<PathBuf> {
    link_target.or_else(|| (!can_link_a_socket).then(|| home_socket.to_owned()))
}

// Which of `records` holds the home's link: the one not draining recorded on `holder_socket`.
fn find_link_holder<'record>(
    records: impl IntoIterator<Item = &'record LastingServiceRecord>,
    holder_socket: Option<&Path>,
) -> Option<usize> {
    let holder_socket = holder_socket?;
    records.into_iter().position(|record| {
        !record.is_draining
            && !record.is_replaced
            && record.physical_socket.as_deref() == Some(holder_socket)
    })
}

/// The first start of the home's service settles every record its folder keeps, under the start's
/// own hold `locked`, the home socket's record: one that does not read is settled, and the service
/// it still names drains; one whose service ended is retired; the running service that holds the
/// home's link is joined, or with none, the link is pointed at the one
/// [`find_joinable`] finds and that one is joined; every other running one drains. With none
/// joined, a launch past the drains on the home's own socket or on the socket the link reaches is
/// settled by [`settle_launch_blocking_drains`]. Fails as a record's read, re-pin, retire or drain
/// fails, as the link's read or move fails, and past `deadline`.
pub(super) async fn reconcile_kept_records(
    service: &CodexService,
    locked: &Arc<LockedServiceRecord>,
    deadline: Instant,
) -> Result<KeptRecordsOutcome, StartFailure> {
    let (running, ended_services) =
        sort_kept_records(read_kept_records(locked).await?, service.socket_path()).await?;
    let link_target = link_target(service.socket_path()).await.map_err(|error| {
        start_failed("The Codex folder's socket link could not be read.", error)
    })?;
    let holder_socket = find_holder_socket(
        link_target.clone(),
        service.socket_path(),
        CAN_LINK_A_SOCKET,
    );
    let holder = find_link_holder(
        running.iter().map(|running| &running.record),
        holder_socket.as_deref(),
    );
    let joined = match holder.zip(holder_socket.clone()) {
        Some(holder) => Some(holder),
        None => {
            restore_link_to_running(service, &running, &ended_services, locked.file(), deadline)
                .await?
        }
    };
    let is_link_unrecorded = link_target.is_some()
        && !running
            .iter()
            .any(|running| running.record.physical_socket == link_target);
    let (join, drained) = join_one_drain_others(service, running, joined).await?;
    if let Some(join) = join {
        return Ok(join);
    }
    let launch_blocking_drains = drained
        .into_iter()
        .filter(|drained| {
            &drained.record_file == locked.file()
                || (drained.physical_socket.is_some() && drained.physical_socket == holder_socket)
        })
        .collect();
    settle_launch_blocking_drains(
        service,
        locked,
        launch_blocking_drains,
        is_link_unrecorded,
        deadline,
    )
    .await
}

/// Joins the one of `running` at `joined`, the chosen index with the socket it dials, and drains
/// every other; answers the join, `None` where none was chosen, and each drain. Fails as a drain
/// fails.
pub(super) async fn join_one_drain_others(
    service: &CodexService,
    running: Vec<RunningRecord>,
    joined: Option<(usize, PathBuf)>,
) -> Result<(Option<KeptRecordsOutcome>, Vec<DrainedRecord>), StartFailure> {
    let (joined_index, mut physical_socket) = joined.unzip();
    let mut join = None;
    let mut drained = Vec::new();
    for (index, running) in running.into_iter().enumerate() {
        if Some(index) == joined_index
            && let Some(physical_socket) = physical_socket.take()
        {
            join = Some(KeptRecordsOutcome::Join {
                physical_socket,
                joining: running.locked,
                lasting: Box::new(running.lasting),
                telemetry: running.record.telemetry,
            });
            continue;
        }
        let record_file = running.locked.file().clone();
        let end = drain_running_record(service, running.locked, running.lasting).await?;
        drained.push(DrainedRecord {
            process: running.record.process,
            record_file,
            physical_socket: running.record.physical_socket,
            end,
        });
    }
    Ok((join, drained))
}

/// Splits the reads `kept` into the records whose service still runs, re-pinned, and the
/// processes of those whose service ended, each of which is retired as [`retire_former_service`]
/// retires it. A record that does not read is settled, and the service it still names joins the
/// running ones barred from joining, on `home_socket` where it names no home socket.
/// Fails as a read, a settle, a re-pin or a retire fails.
pub(super) async fn sort_kept_records(
    kept: Vec<KeptRead>,
    home_socket: &Path,
) -> Result<(Vec<RunningRecord>, Vec<ProcessRecord>), StartFailure> {
    let mut readable = Vec::new();
    let mut settled = Vec::new();
    for (locked, read) in kept {
        match read {
            Ok(Some(record)) => readable.push((locked, record)),
            Ok(None) => {}
            Err(error) if UnreadableServiceRecord::is_cause_of(&error) => {
                if let Some((lasting, record)) =
                    settle_unreadable_record(&locked, &error, home_socket).await?
                {
                    settled.push(RunningRecord {
                        locked,
                        record,
                        lasting,
                    });
                }
            }
            Err(error) => return Err(record_read_failed(error)),
        }
    }
    let (mut running, ended) = repin_kept_records(readable).await?;
    running.extend(settled);
    let mut ended_services = Vec::new();
    for (locked, record) in ended {
        ended_services.push(record.process.clone());
        retire_former_service(&locked, record).await?;
    }
    Ok((running, ended_services))
}

// Splits `kept` into the records whose service still runs, re-pinned, and those whose service
// ended, touching neither. Fails as a re-pin fails.
async fn repin_kept_records(
    kept: Vec<KeptRecord>,
) -> Result<(Vec<RunningRecord>, Vec<KeptRecord>), StartFailure> {
    let mut running = Vec::new();
    let mut ended = Vec::new();
    for (locked, record) in kept {
        match repin(record.process.clone()).await? {
            Some(lasting) => running.push(RunningRecord {
                locked,
                record,
                lasting,
            }),
            None => ended.push((locked, record)),
        }
    }
    Ok((running, ended))
}

/// Which of `running` a start may join, with the socket it dials: one neither draining nor
/// replaced by a service started beside it, whose socket is recorded, the record `own` first.
pub(super) fn find_joinable(
    running: &[RunningRecord],
    own: &LastingServiceRecordFile,
) -> Option<(usize, PathBuf)> {
    running
        .iter()
        .enumerate()
        .filter(|(_index, running)| !running.record.is_draining && !running.record.is_replaced)
        .filter_map(|(index, running)| {
            let physical_socket = running.record.physical_socket.as_ref()?;
            Some((index, physical_socket, running.locked.file() != own))
        })
        .min_by_key(|(_index, _physical_socket, is_other)| *is_other)
        .map(|(index, physical_socket, _is_other)| (index, physical_socket.clone()))
}

/// A later start of the home's service reads only its own records, under the start's own hold
/// `locked`, the home socket's record: the one its last process was kept in is retired, and the
/// home socket's own is retired too, or while it drains, settled by
/// [`settle_launch_blocking_drains`], since it holds that socket until it ends. Fails as a record's
/// read, re-pin, retire or drain fails, and past `deadline`.
pub(super) async fn settle_own_records(
    service: &CodexService,
    locked: &Arc<LockedServiceRecord>,
    deadline: Instant,
) -> Result<KeptRecordsOutcome, StartFailure> {
    let socket = service.socket_path();
    retire_last_process_record(service, locked).await?;
    if let Some(record) = read_record_untouched(locked).await?
        && record.is_draining
        && let Some(lasting) = repin(record.process.clone()).await?
    {
        let end = drain_running_record(service, Arc::clone(locked), lasting).await?;
        let link_target = link_target(socket).await.map_err(|error| {
            start_failed("The Codex folder's socket link could not be read.", error)
        })?;
        let is_link_unrecorded = link_target.is_some() && link_target != record.physical_socket;
        let drain = DrainedRecord {
            process: record.process,
            record_file: locked.file().clone(),
            physical_socket: record.physical_socket,
            end,
        };
        return settle_launch_blocking_drains(
            service,
            locked,
            vec![drain],
            is_link_unrecorded,
            deadline,
        )
        .await;
    }
    retire_kept_record(locked, service.lasting_process().as_ref()).await?;
    Ok(KeptRecordsOutcome::LaunchOnHome)
}

/// Drains the running service `lasting`, whose record is kept under `locked`, through the
/// driver's drains, over its recorded socket where it takes no signal. Fails as the drain does.
pub(super) async fn drain_running_record(
    service: &CodexService,
    locked: Arc<LockedServiceRecord>,
    lasting: LastingCodexService,
) -> Result<LastingServiceDrainWatch, StartFailure> {
    service
        .dependencies()
        .drains
        .drain(&locked, Arc::new(lasting))
        .await
        .map_err(|error| start_failed("A former Codex service could not be asked to drain.", error))
}

// With nothing joined, settles the drains a launch on the home's own socket would meet. Where the
// home's path is a link, nothing is waited for: a drain on the home's own socket is launched
// beside, unless a listener no record names answers through the link, `is_link_unrecorded`, which
// the folder's socket path joins; and the link is taken off a drain on a socket of its own under
// Codex's start lock, so the home's socket is free at once. Where the path is the socket itself,
// each drain is waited for until `deadline`. Fails as the start lock, the link's move or the
// socket's probe fails, and past `deadline`.
async fn settle_launch_blocking_drains(
    service: &CodexService,
    locked: &Arc<LockedServiceRecord>,
    drains: Vec<DrainedRecord>,
    is_link_unrecorded: bool,
    deadline: Instant,
) -> Result<KeptRecordsOutcome, StartFailure> {
    if drains.is_empty() {
        return Ok(KeptRecordsOutcome::LaunchOnHome);
    }
    if !CAN_LINK_A_SOCKET {
        for drain in drains {
            drain.settle(locked, deadline).await?;
        }
        return Ok(KeptRecordsOutcome::LaunchOnHome);
    }
    if drains
        .iter()
        .any(|drain| &drain.record_file == locked.file())
    {
        let is_unrecorded_listening = is_link_unrecorded
            && is_listening(service.socket_path()).await.map_err(|error| {
                start_failed("The Codex folder's socket could not be reached.", error)
            })?;
        return Ok(if is_unrecorded_listening {
            KeptRecordsOutcome::LaunchOnHome
        } else {
            KeptRecordsOutcome::LaunchBeside
        });
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    let start_lock = take_start_lock(&service.home().codex_home, remaining).await?;
    for drain in drains {
        if let Some(socket) = drain.physical_socket {
            clear_draining_socket_link(&start_lock, service.socket_path(), &socket, &drain.process)
                .await
                .map_err(|error| {
                    start_failed(
                        "The Codex folder's socket link could not be taken off a draining service.",
                        error,
                    )
                })?;
        }
    }
    // A plain `codex` that waited on the lock finds the home's socket free.
    drop(start_lock);
    Ok(KeptRecordsOutcome::LaunchOnHome)
}

// With no running service holding the home's link, points it under Codex's start lock at the one
// of `running` a start may join, as [`find_joinable`] reads it against `own`, never over a service
// answering on it unless it is one of `ended_services`, the processes the records showed ended;
// answers which of `running` it names with that socket, `None` where none can take it or another
// service answers on it.
async fn restore_link_to_running(
    service: &CodexService,
    running: &[RunningRecord],
    ended_services: &[ProcessRecord],
    own: &LastingServiceRecordFile,
    deadline: Instant,
) -> Result<Option<(usize, PathBuf)>, StartFailure> {
    let Some((index, physical_socket)) = find_joinable(running, own) else {
        return Ok(None);
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    let start_lock = take_start_lock(&service.home().codex_home, remaining).await?;
    let is_pointed = restore_socket_link(
        &start_lock,
        service.socket_path(),
        &physical_socket,
        &running[index].record.process,
        ended_services,
    )
    .await
    .map_err(|error| {
        start_failed(
            "The Codex folder's socket link could not be pointed at its running service.",
            error,
        )
    })?;
    // A plain `codex` that waited on the lock reads the link once it is free.
    drop(start_lock);
    Ok(is_pointed.then_some((index, physical_socket)))
}

impl DrainedRecord {
    /// Confirm the prior process has released its socket and account files
    /// before reusing them. Retire only its own record under the startup lock.
    pub(super) async fn settle(
        self,
        locked: &LockedServiceRecord,
        deadline: Instant,
    ) -> Result<(), StartFailure> {
        wait_for_drain_end(self.end, deadline).await?;
        let retiring = locked
            .sibling(self.record_file)
            .map_err(record_read_failed)?;
        retire_drained_service(&Arc::new(retiring), &self.process).await
    }
}

async fn wait_for_drain_end(
    mut end: LastingServiceDrainWatch,
    deadline: Instant,
) -> Result<(), StartFailure> {
    let exited = async {
        end.wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|end| *end)
    };
    match tokio::time::timeout_at(deadline, exited).await {
        Ok(Some(LastingServiceDrainEnd::Exited | LastingServiceDrainEnd::Ended)) => Ok(()),
        Ok(Some(LastingServiceDrainEnd::CalledOff)) => Err(super::start_stood_down()),
        Ok(Some(LastingServiceDrainEnd::Failed) | None) => {
            Err(StartFailure::from(CodexError::Transport {
                detail: "The previous Codex service could not be confirmed stopped.".to_owned(),
                cause: None,
            }))
        }
        Err(elapsed) => Err(StartFailure::from(CodexError::Transport {
            detail: "The Codex folder's socket is held by a former service still finishing its \
                     running replies."
                .to_owned(),
            cause: Some(Box::new(elapsed)),
        })),
    }
}
