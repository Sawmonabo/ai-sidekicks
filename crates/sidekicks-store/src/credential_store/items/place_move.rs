//! The move of the daemon's own secrets between the login keychain and the items file of a Mac's
//! service running while the person is logged out, and the check that a place takes a value now.
//!
//! The place record names where the secrets are and, during a move, where they go, so a move a
//! crash stopped partway finishes in the same direction at the next start. A move begun here that a
//! call refuses is put back, its record at its start again, so a start finds nothing to finish. A
//! move begins only here; a start finishes one the record names and never begins one.

use std::path::Path;

use sidekicks_contracts::daemon::secrets_place::{
    PlaceRecord, SecretsMoveDestination, SecretsPlace,
};
use sidekicks_contracts::keychain::KeychainRefusalCause;

use crate::credential_store::KeychainRefusal;
use crate::credential_store::items::state::RecordState;
use crate::credential_store::items::{
    Check, SecretItems, mismatch, not_offered, os_service_name, probe_account, unreadable_record,
};
use crate::credential_store::os::{
    CredentialStoreAccess, KEYCHAIN_CALL_TIMEOUT, KeychainTurn, OsCredentialStore, SecretsOffer,
};
use crate::credential_store::service::KeychainService;

impl SecretItems {
    /// Moves every item into `destination` under the place lock: a move the record names is
    /// finished first, then the items move from the other place of the pair, each written, read
    /// back, then deleted from its source. No record moves nothing, since the first start picks the
    /// place itself. Fails with [`KeychainRefusal`] when the record cannot be read, names a place
    /// outside the pair, or a call is refused. The move it begins is then put back, its record at
    /// its start, unless an item cannot be written back, when the record names the move; a recorded
    /// move it finishes stays recorded. The refusal names each step of a put-back that failed.
    pub async fn move_to(
        &self,
        destination: SecretsMoveDestination,
    ) -> Result<(), KeychainRefusal> {
        let mut state = self.state.write().await;
        self.read_record_once(&mut state).await;
        let mut record = match &state.record {
            RecordState::Present(record) => *record,
            RecordState::Unreadable(reason) => return Err(unreadable_record(reason)),
            RecordState::Unread | RecordState::Absent => return Ok(()),
        };
        if let Some(moving_to) = record.moving_to() {
            self.finish_move(&mut state, record, moving_to).await?;
            record = PlaceRecord::settled(moving_to);
        }
        // The pair is the login keychain and the logged-out service's items file; any other place
        // refuses with nothing moved.
        let source = match record.place() {
            place @ (SecretsPlace::OperatingSystem | SecretsPlace::LoggedOutServiceFile) => place,
            SecretsPlace::SealedFile => return Err(outside_the_pair("the sealed items file")),
            SecretsPlace::PlainFile { .. } => return Err(outside_the_pair("the plain items file")),
        };
        let target = pair_place(destination);
        if source == target {
            return Ok(());
        }
        self.finish_move(&mut state, PlaceRecord::settled(source), target)
            .await
            .map(drop)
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
            match Self::check_keychain(&store.keychain(&service), &account).await {
                Check::Accepted => Ok(()),
                Check::Mismatch => Err(mismatch()),
                Check::Refused(refusal) => Err(refusal),
            }
        })
    }
}

// The store's place a move's destination names.
fn pair_place(destination: SecretsMoveDestination) -> SecretsPlace {
    match destination {
        SecretsMoveDestination::LoggedOutServiceFile => SecretsPlace::LoggedOutServiceFile,
        SecretsMoveDestination::OperatingSystem => SecretsPlace::OperatingSystem,
    }
}

// The refusal of a move from `kept_in`, a place outside the pair, nothing moved.
fn outside_the_pair(kept_in: &str) -> KeychainRefusal {
    KeychainRefusal::new(
        KeychainRefusalCause::Unavailable,
        format!("the secrets are kept in {kept_in}, which no move takes them from"),
    )
}
