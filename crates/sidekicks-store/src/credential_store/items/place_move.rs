//! The move of the daemon's own secrets between the login keychain and the items file of a Mac's
//! service running while the person is logged out, and the check that a place takes a value now.
//!
//! The place record names where the secrets are and, during a move, where they go, so a move a
//! crash stopped partway finishes in the same direction at the next start. A move begun here that a
//! call refuses returns to its start only after a complete rollback. An unresolved move keeps its
//! direction. A start finishes one the record names and never begins one.

use std::path::Path;

use sidekicks_contracts::daemon::secrets_place::{
    PlaceRecord, SecretsMoveDestination, SecretsPlace,
};
use sidekicks_contracts::keychain::KeychainRefusalCause;
use sidekicks_std::keyed_lock::HeldWorkEnd;

use crate::credential_store::KeychainRefusal;
use crate::credential_store::items::state::{PlaceState, RecordState};
use crate::credential_store::items::{
    Check, MoveRefusal, ProviderMove, SecretItems, mismatch, not_offered, os_service_name,
    probe_account, unreadable_record,
};
use crate::credential_store::os::{
    CredentialStoreAccess, KEYCHAIN_CALL_TIMEOUT, KeychainTurn, OsCredentialStore, SecretsOffer,
};
use crate::credential_store::place::{self, SelectedRecord, pair_place};
use crate::credential_store::service::KeychainService;

impl SecretItems {
    /// Inspect the direction at startup without probing a store or sweeping files.
    /// Keep only a pending selection for recovery. Fail if the record cannot be read.
    pub async fn pending_move(&self) -> Result<Option<SecretsMoveDestination>, KeychainRefusal> {
        let mut state = self.state.write().await;
        let Some(selected) = self.inspect_move(&state).await? else {
            return Ok(None);
        };
        let Some(direction) = selected.value.moving_to() else {
            return Ok(None);
        };
        state.reset(RecordState::Present(selected));
        Ok(Some(move_destination(direction)?))
    }

    /// Validate and retain the record before discovering any provider sign-ins.
    /// Fail on an unsafe record or a source outside the supported pair.
    pub async fn check_move(&self) -> Result<(), KeychainRefusal> {
        let mut state = self.state.write().await;
        let selected = self.inspect_move(&state).await?;
        if let Some(record) = &selected {
            move_destination(record.value.place())?;
        }
        state.reset(selected.map_or(RecordState::Absent, RecordState::Present));
        Ok(())
    }

    // Inspect behind any worker that outlived the caller. A prior selection
    // cannot be replaced by a new occupant even when the bytes match.
    async fn inspect_move(
        &self,
        state: &PlaceState,
    ) -> Result<Option<SelectedRecord>, KeychainRefusal> {
        self.within_call_time(async {
            let _turn = self.record_calls.lock().await;
            if matches!(state.record, RecordState::Unread) {
                return self.inspect_record().await;
            }
            let check = self.record_check(state.record.snapshot());
            tokio::task::spawn_blocking(move || check())
                .await
                .map_err(HeldWorkEnd::Interrupted)??;
            selected_record(state)
        })
        .await?
    }

    /// Finish any interrupted transfer before starting one in the requested
    /// direction. Keep provider sign-ins and daemon items under the same record.
    /// A refused step is unchanged only before the move or after full rollback.
    pub async fn move_to(
        &self,
        destination: SecretsMoveDestination,
        mut providers: Option<&mut dyn ProviderMove>,
    ) -> Result<(), MoveRefusal> {
        let mut state = self.state.write().await;
        self.read_record_once(&mut state)
            .await
            .map_err(MoveRefusal::Unchanged)?;
        self.verify_record(state.record.snapshot())
            .await
            .map_err(MoveRefusal::Unresolved)?;
        let record = selected_record(&state)
            .map_err(MoveRefusal::Unchanged)?
            .map(|record| record.value);
        if let Some(pending) = record.and_then(PlaceRecord::moving_to) {
            let direction = move_destination(pending).map_err(MoveRefusal::Unresolved)?;
            self.finish_move(&mut state, direction, destination, &mut providers)
                .await
                .map_err(|failure| MoveRefusal::Unresolved(failure.into()))?;
            if direction == destination {
                return Ok(());
            }
            // Even a clean refusal now follows a committed recovery.
            return self
                .finish_move(&mut state, destination, destination, &mut providers)
                .await
                .map_err(|failure| MoveRefusal::Unresolved(failure.into()));
        }

        let needs_move = match record {
            Some(record) => {
                move_destination(record.place()).map_err(MoveRefusal::Unchanged)? != destination
            }
            // Before a first recorded pick, only an installation moving real
            // login sign-ins into files establishes a source for the move.
            None if providers
                .as_ref()
                .is_some_and(|provider| provider.has_sign_ins()) =>
            {
                if destination == SecretsMoveDestination::OperatingSystem {
                    return Err(MoveRefusal::Unchanged(KeychainRefusal::new(
                        KeychainRefusalCause::Unavailable,
                        "the place record is missing, so the sign-ins cannot be moved back",
                    )));
                }
                true
            }
            None => false,
        };
        if needs_move {
            return self
                .finish_move(&mut state, destination, destination, &mut providers)
                .await;
        }
        if let Some(provider) = providers {
            provider
                .confirm(
                    destination,
                    false,
                    self.record_check(state.record.snapshot()),
                )
                .await?;
            self.verify_record(state.record.snapshot())
                .await
                .map_err(MoveRefusal::Unresolved)?;
        }
        Ok(())
    }

    // The destination check takes the original selection. After any abandoned
    // wait force the next request to read behind outstanding workers.
    async fn finish_move(
        &self,
        state: &mut PlaceState,
        direction: SecretsMoveDestination,
        requested: SecretsMoveDestination,
        providers: &mut Option<&mut dyn ProviderMove>,
    ) -> Result<(), MoveRefusal> {
        let mut selected = selected_record(state).map_err(MoveRefusal::Unchanged)?;
        let source = place::move_source(selected.as_ref());
        let target = pair_place(direction);
        let check = self.record_check(state.record.snapshot());
        match self.check(target, Some(check)).await {
            Check::Accepted => {}
            Check::Mismatch => return Err(MoveRefusal::Unchanged(mismatch())),
            Check::Refused(refusal) => return Err(MoveRefusal::Unchanged(refusal)),
        }
        let from = |service| self.place_keychain(source, service);
        let to = |service| self.place_keychain(target, service);
        state.reset(RecordState::Unread);
        place::move_items(
            self,
            &mut selected,
            direction,
            requested,
            &from,
            &to,
            providers,
        )
        .await?;
        let selected = selected.expect("a completed move records the destination");
        self.verify_record(Some(&selected.snapshot))
            .await
            .map_err(MoveRefusal::Unresolved)?;
        state.record = RecordState::Present(selected);
        tracing::info!(place = ?target, "the daemon's secrets moved");
        state.accept(target);
        Ok(())
    }

    /// Prepare a login keychain check without opening or locking the data folder.
    /// Fail on missing randomness, then report the store's refusal when the check runs.
    pub fn login_keychain_check(
        data_folder: &Path,
        access: &dyn CredentialStoreAccess,
    ) -> Result<impl Future<Output = Result<(), KeychainRefusal>> + use<>, getrandom::Error> {
        let account = probe_account()?;
        let service = os_service_name(data_folder, KeychainService::Probe);
        let offer = access.offer();
        Ok(async move {
            let SecretsOffer::OperatingSystem(open) = offer else {
                return Err(not_offered());
            };
            let store = OsCredentialStore::new(open, KeychainTurn::new(KEYCHAIN_CALL_TIMEOUT));
            match Self::check_keychain(&store.keychain(&service), &account, None).await {
                Check::Accepted => Ok(()),
                Check::Mismatch => Err(mismatch()),
                Check::Refused(refusal) => Err(refusal),
            }
        })
    }
}

fn selected_record(state: &PlaceState) -> Result<Option<SelectedRecord>, KeychainRefusal> {
    match &state.record {
        RecordState::Present(record) => Ok(Some(record.clone())),
        RecordState::Unreadable(reason, _) => Err(unreadable_record(reason)),
        RecordState::Absent => Ok(None),
        RecordState::Unread => unreachable!("the move selected its record"),
    }
}

fn move_destination(place: SecretsPlace) -> Result<SecretsMoveDestination, KeychainRefusal> {
    match place {
        SecretsPlace::OperatingSystem => Ok(SecretsMoveDestination::OperatingSystem),
        SecretsPlace::LoggedOutServiceFile => Ok(SecretsMoveDestination::LoggedOutServiceFile),
        SecretsPlace::SealedFile => Err(outside_the_pair("the sealed items file")),
        SecretsPlace::PlainFile { .. } => Err(outside_the_pair("the plain items file")),
    }
}

// The refusal of a move from `kept_in`, a place outside the pair, nothing moved.
fn outside_the_pair(kept_in: &str) -> KeychainRefusal {
    KeychainRefusal::new(
        KeychainRefusalCause::Unavailable,
        format!("the secrets are kept in {kept_in}, which no move takes them from"),
    )
}
