//! The erase of every item this install made, from the operating system's store and the items file,
//! checked before the erase answers and done before the data folder goes, and the relink's emptying
//! of a sealed items file that cannot be opened.

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::daemon::secrets_place::{PlaceRecord, SecretsPlace};
use sidekicks_contracts::keychain::KeychainRefusalCause;

use crate::credential_store::KeychainRefusal;
use crate::credential_store::file::FileRemoval;
use crate::credential_store::items::state::{PlaceState, RecordState};
use crate::credential_store::items::{SecretItems, os_service_name};
use crate::credential_store::os::OsCredentialStore;
use crate::credential_store::service::KeychainService;

// How an erase treats the operating system's store: one it must empty refuses the erase when it
// cannot be used; one it empties as far as it answers is left, logged, when it does not.
#[derive(Clone, Copy)]
enum OperatingSystemSweep {
    Required,
    WhenAnswering,
}

#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the erase checks and empties the secret items, and the relink empties a sealed \
                  file that cannot be opened"
    )
)]
impl SecretItems {
    /// Lists this install's items of every service in every place the erase must empty, before the
    /// erase answers, so a locked store raises its unlock prompt while the person is at the screen.
    /// Fails with [`KeychainRefusal`] when the operating system's store must be emptied and is
    /// locked or cannot be used; nothing is erased then.
    pub async fn check_for_erase(&self) -> Result<(), KeychainRefusal> {
        let _state = self.state.write().await;
        if self.os_store.is_none() {
            return Ok(());
        }
        let record = self
            .within_call_time(async {
                let _turn = self.record_calls.lock().await;
                self.record_snapshot().await
            })
            .await?;
        if let Some((os_store, sweep)) = self.operating_system_sweep(record) {
            for service in KeychainService::ALL {
                let name = os_service_name(&self.data_folder, service);
                if let Err(refusal) = os_store.check_items(&name).await {
                    self.skip_sweep(sweep, refusal)?;
                    break;
                }
            }
        }
        Ok(())
    }

    /// Deletes every item this install made: each service's items filed under this data folder's
    /// names in the operating system's store, probe leftovers and items it cannot name included,
    /// never another install's, and the items file, sealed or plain, opening none of its items.
    /// Fails with [`KeychainRefusal`] at the first item a store that must be emptied refuses, or
    /// when the file's removal gives no answer within a call's time, before the data folder goes,
    /// so the erase can run again.
    pub async fn erase_all(&self) -> Result<(), KeychainRefusal> {
        let mut state = self.state.write().await;
        self.read_record_once(&mut state).await?;
        self.verify_record(state.record.snapshot()).await?;
        let record = match &state.record {
            RecordState::Present(record) => Ok(Some(record.value)),
            RecordState::Absent => Ok(None),
            RecordState::Unreadable(reason, _) => Err(super::unreadable_record(reason)),
            RecordState::Unread => unreachable!("the record was selected for the erase"),
        };
        if let Some((os_store, sweep)) = self.operating_system_sweep(record) {
            for service in KeychainService::ALL {
                let name = os_service_name(&self.data_folder, service);
                let check = self.record_check(state.record.snapshot());
                match os_store.erase_items(&name, check).await {
                    Ok(selection) => selection?,
                    Err(refusal) => {
                        self.skip_sweep(sweep, refusal)?;
                        break;
                    }
                }
            }
        }
        // Finish any outstanding store mutation and exclude queued callers until
        // this instance can no longer start work, even while the daemon closes.
        let _turn = self
            .within_call_time(self.keychain_turn.lock.acquire(()))
            .await?;
        self.remove_files(&mut state).await?;
        self.items_file.data_folder.withdraw();
        state.reset(RecordState::Unread);
        Ok(())
    }

    /// Empties the items file and the place record when the sealed file cannot be opened, for any
    /// cause, then picks the place again as at a first start; a place that opens is kept and
    /// answered. A cause this run already holds empties the place without checking it again. The
    /// wait for the place is a turn, untimed; the check and the new pick keep their steps' own
    /// times, and each removal takes a call's time. Fails with [`KeychainRefusal`] when the file or
    /// the record cannot be removed, when the new pick is refused, or when a step runs out of its
    /// time.
    pub(crate) async fn empty_place(&self) -> Result<SecretsPlace, KeychainRefusal> {
        let mut state = self.state.write().await;
        if state.view().cannot_open.is_none() {
            match self.settle_held(&mut state).await {
                Ok(place) => return Ok(place),
                Err(refusal) if state.view().cannot_open.is_none() => return Err(refusal),
                Err(_cannot_open) => {}
            }
        }
        tracing::warn!(
            cause = ?state.view().cannot_open,
            file = %self.items_file.file_path().display(),
            "the sealed secrets cannot be opened, so the relink deletes them and picks their place \
             again"
        );
        self.remove_files(&mut state).await?;
        self.settle_held(&mut state).await
    }

    // Keep the record until both stores have been emptied. Neither an abandoned
    // wait nor a failed unlink can let the next pick race that worker.
    async fn remove_files(&self, state: &mut PlaceState) -> Result<(), KeychainRefusal> {
        let record = state.record.snapshot().cloned();
        self.remove_items_file(record.as_ref(), FileRemoval::All)
            .await?;
        state.reset(RecordState::Unread);
        self.remove_record(record).await?;
        state.reset(RecordState::Absent);
        Ok(())
    }

    // The operating system's store and how the erase treats it, or `None` where the machine offers
    // none, as on Linux. It must be emptied when the record names it, and when the record cannot be
    // read, since the record may name it. Otherwise it is emptied as far as it answers, for the
    // items a data folder removed by hand left there.
    fn operating_system_sweep(
        &self,
        record: Result<Option<PlaceRecord>, KeychainRefusal>,
    ) -> Option<(&Arc<OsCredentialStore>, OperatingSystemSweep)> {
        let os_store = self.os_store.as_ref()?;
        let sweep = match record {
            Ok(Some(record)) if record.names_operating_system() => OperatingSystemSweep::Required,
            Err(unreadable) => {
                tracing::warn!(
                    error = &unreadable as &(dyn Error + 'static),
                    "the secrets' place record cannot be read, so the erase must empty the \
                     operating system's store"
                );
                OperatingSystemSweep::Required
            }
            Ok(_record) => OperatingSystemSweep::WhenAnswering,
        };
        Some((os_store, sweep))
    }

    // A store the erase must empty refuses with `refusal`; one it empties as far as it answers is
    // left, logged.
    fn skip_sweep(
        &self,
        sweep: OperatingSystemSweep,
        refusal: KeychainRefusal,
    ) -> Result<(), KeychainRefusal> {
        match sweep {
            OperatingSystemSweep::Required => Err(refusal),
            OperatingSystemSweep::WhenAnswering => {
                tracing::info!(
                    error = &refusal as &(dyn Error + 'static),
                    file = %self.items_file.file_path().display(),
                    "the erase leaves the operating system's store, which does not hold the \
                     secrets and does not answer"
                );
                Ok(())
            }
        }
    }
}
