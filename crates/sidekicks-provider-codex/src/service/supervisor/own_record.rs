//! The record file a service names as its own lasting process's: the name a start publishes and
//! a daemon stop reads under the folder's lock, its identity across a crash, its retire
//! once that process ended, its mark once a service started beside it took its place, and a later
//! start's retire of the record its last process was kept in.

use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::sync::Arc;

use sidekicks_platforms::ProcessRecord;
use sidekicks_std::mutex_lock::lock;

use crate::service::record::{LastingServiceRecordFile, LockedServiceRecord};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::start::kept_records::{lock_record, on_record, retire_kept_record};
use crate::service::supervisor::start::{StartFailure, start_failed};
use crate::session::errors::CodexError;

/// The record identity a supervisor owns even after a crash. Every new attempt publishes
/// a fresh Arc so late teardown cannot restore an older name over the next launch.
pub(super) struct OwnedServiceRecord {
    file: LastingServiceRecordFile,
    process: ProcessRecord,
}

/// A launch or join keeps its publication until it hands the process back for teardown.
pub(super) struct PublishedRecordFile<'service> {
    service: &'service CodexService,
    publication: Option<EarlierRecordFile>,
}

/// The publication to undo when an attempt does not go live.
pub(super) struct EarlierRecordFile {
    published: Arc<OwnedServiceRecord>,
    previous: Option<Arc<OwnedServiceRecord>>,
}

impl CodexService {
    /// The exact process this service last published, including while reconnecting.
    pub(crate) fn lasting_process(&self) -> Option<ProcessRecord> {
        lock(&self.owned_record)
            .as_ref()
            .map(|record| record.process.clone())
    }

    /// Which record a daemon stop must leave to this service.
    pub(super) fn process_record_file(&self) -> Option<LastingServiceRecordFile> {
        lock(&self.owned_record)
            .as_ref()
            .map(|record| record.file.clone())
    }

    /// Adopting a joined listener or a transient child ends ownership of any old record.
    pub(super) fn forget_owned_record(&self) {
        *lock(&self.owned_record) = None;
    }
}

impl<'service> PublishedRecordFile<'service> {
    /// Publishes the intended record before writing it, under the folder lock.
    pub(super) fn publish(
        service: &'service CodexService,
        file: LastingServiceRecordFile,
        process: &ProcessRecord,
    ) -> Self {
        let published = Arc::new(OwnedServiceRecord {
            file,
            process: process.clone(),
        });
        let previous = lock(&service.owned_record).replace(Arc::clone(&published));
        Self {
            service,
            publication: Some(EarlierRecordFile {
                published,
                previous,
            }),
        }
    }

    /// Keeps this publication until adoption or a failed start's teardown.
    pub(super) fn hand_back(mut self) -> EarlierRecordFile {
        self.publication
            .take()
            .expect("a publication is handed back once")
    }
}

impl EarlierRecordFile {
    /// Restores a name only when no other attempt took its place.
    pub(super) fn restore(self, service: &CodexService) {
        let mut current = lock(&service.owned_record);
        if current
            .as_ref()
            .is_some_and(|held| Arc::ptr_eq(held, &self.published))
        {
            *current = self.previous;
        }
    }
}

impl Drop for PublishedRecordFile<'_> {
    fn drop(&mut self) {
        if let Some(publication) = self.publication.take() {
            publication.restore(self.service);
        }
    }
}

/// The record file of the lasting service on the socket `service` dials, where a start of it
/// records the process it launches. Fails as [`LastingServiceRecordFile::of_socket`] does.
pub(crate) async fn socket_record_file(
    service: &CodexService,
    socket: &Path,
) -> io::Result<LastingServiceRecordFile> {
    let data = service.dependencies().data_folder.clone();
    let home = service.home().codex_home.clone();
    let socket = socket.to_owned();
    tokio::task::spawn_blocking(move || LastingServiceRecordFile::of_socket(&data, &home, &socket))
        .await?
}

/// The record files a daemon stop leaves to `services`, which the kept stop skips: the record of
/// each of the daemon's own services, which its supervisor stops, the one a launch or a join under
/// way publishes first among them, and a joined service's, left alone because the daemon never
/// stops it. Each service's socket's record is among them too; a record whose Codex folder no
/// longer resolves cannot be named, so the kept stop takes it.
pub(super) fn live_record_files(
    services: &[Arc<CodexService>],
) -> HashSet<LastingServiceRecordFile> {
    services
        .iter()
        .flat_map(|service| {
            [
                service.process_record_file(),
                LastingServiceRecordFile::of_socket(
                    &service.dependencies().data_folder,
                    &service.home().codex_home,
                    service.socket_path(),
                )
                .ok(),
            ]
        })
        .flatten()
        .collect()
}

/// Retires the record of the process `service`'s last start brought up,
/// once that process has ended and nothing starts it again. Fails as the record's lock or its
/// retire does.
pub(super) async fn retire_own_record(service: &CodexService) -> Result<(), CodexError> {
    let Some(owned) = lock(&service.owned_record).clone() else {
        return Ok(());
    };
    let locked = lock_record(owned.file.clone())
        .await
        .map_err(|failure| failure.error)?;
    retire_kept_record(&locked, Some(&owned.process))
        .await
        .map_err(|failure| failure.error)
}

/// Marks the record of `service`'s lasting process replaced, as a service started beside it on
/// an account's home takes its place, so a daemon restarted before it is retired joins that one
/// and drains this one; a missing record is left missing. Fails as the record's name, lock, read
/// or write does.
pub(crate) async fn mark_own_record_replaced(service: &CodexService) -> Result<(), CodexError> {
    let Some(owned) = lock(&service.owned_record).clone() else {
        return Ok(());
    };
    let locked = lock_record(owned.file.clone())
        .await
        .map_err(|failure| failure.error)?;
    on_record(&locked, move |locked| {
        let Some(mut record) = locked.read()? else {
            return Ok(());
        };
        if record.process != owned.process {
            return Err(io::Error::other(
                "the original Codex service's record changed",
            ));
        }
        record.is_replaced = true;
        locked.write(&record)
    })
    .await
    .map_err(|error| CodexError::Transport {
        detail: "The replaced Codex service's record could not be marked.".to_owned(),
        cause: Some(Box::new(error)),
    })
}

/// Retires the record `service`'s last process was kept in, under the start's hold `locked` of
/// the home socket's record, where that is another record; the home socket's own is left to the
/// caller. Fails as the record's retire does.
pub(super) async fn retire_last_process_record(
    service: &CodexService,
    locked: &LockedServiceRecord,
) -> Result<(), StartFailure> {
    let owned = lock(&service.owned_record).clone();
    if let Some(last) = owned
        && last.file != *locked.file()
    {
        let last_record = locked
            .sibling(last.file.clone())
            .map_err(|error| start_failed("The Codex folder's records changed.", error))?;
        retire_kept_record(&Arc::new(last_record), Some(&last.process)).await?;
    }
    Ok(())
}
