//! Withdraw authority from the offline copy before it can become the account database.

use jiff::Timestamp;
use serde::Deserialize;

use super::devices::Changes;
use super::token::refresh_family::{FamilyRevokeReason, revoke_family};
use crate::account_store::{AccountStore, AccountStoreError};

/// End every saved sign-in and pending ceremony, disable Remote Control and withdraw push
/// addresses in one write. Leave the signed history and enrolled keys as recorded.
pub(crate) fn close_access(
    store: &impl AccountStore,
    now: Timestamp,
) -> Result<(), AccountStoreError> {
    #[derive(Deserialize)]
    struct Family {
        family_id: String,
    }

    store.write_step(|store| {
        store.run_script(
            "DELETE FROM webauthn_challenges;
             DELETE FROM authorization_requests;
             UPDATE machines SET remote_control = 0, forwarding_region = NULL,
                                 zone_label = NULL, challenge_value = NULL, challenge_expires_at = NULL;
             UPDATE devices SET push_platform = NULL, push_address = NULL,
                                push_registered_at_ms = NULL;",
        )?;
        // No sockets or subscribers exist during offline recovery. Deleting the live
        // family also drops the pending links and previously issued pairing receipts.
        while let Some(row) = store
            .query::<Family>("SELECT family_id FROM refresh_token_families LIMIT 1", &[])?
            .pop()
        {
            revoke_family(
                store,
                &mut Changes::default(),
                &row.family_id,
                FamilyRevokeReason::SignOut,
                now,
            )?;
        }
        Ok(())
    })
}
