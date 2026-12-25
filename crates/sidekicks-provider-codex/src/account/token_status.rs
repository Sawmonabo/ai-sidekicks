//! Codex's status read of a pasted API key: a service of the daemon's own, started for the one
//! read in a folder made for it under the data folder, handed the key with
//! `account/login/start {type: "apiKey"}` on the ephemeral store and asked `account/read`, so no
//! file in the account's home is opened or written.

use secrecy::SecretString;
use sidekicks_contracts::provider::account::record::ProviderAuthMode;
use sidekicks_provider::account::read_folder::run_in_read_folder;
use sidekicks_provider::driver::contract::error::DriverError;

use crate::account::CodexAccountLegs;
use crate::account::api_key::log_in_with_api_key;
use crate::account::sign_in::read_signed_in_mode;

/// The data folder's folder of the status reads' own folders, one per read.
const CODEX_TOKEN_STATUS_FOLDER: [&str; 2] = ["codex", "token-status"];

/// Reads how Codex signs in with the pasted API key `token`, on a service started for the read in
/// a folder made for it and removed after it: the mode `account/read` reports once the key is
/// handed, else `None`. The service is stopped whatever the read answered, and a read its caller's
/// bound drops ends the service's process and removes the folder. Fails as the folder cannot be
/// made, the service cannot start, a request fails or Codex refuses the key, and where the reply
/// cannot be read.
pub(super) async fn read_codex_token_status(
    legs: &CodexAccountLegs,
    token: &SecretString,
) -> Result<Option<ProviderAuthMode>, DriverError> {
    let guest = legs.registry.preferred_guest(None).await?;
    run_in_read_folder(
        &legs.dependencies.data_folder,
        guest.as_deref(),
        &CODEX_TOKEN_STATUS_FOLDER,
        async |folder| {
            let held = legs
                .registry
                .hold_token_status_service(folder, guest.as_ref())
                .await?;
            let read = async {
                let connection = held.service().connection()?;
                log_in_with_api_key(&connection, token.clone()).await?;
                read_signed_in_mode(&connection).await
            }
            .await;
            held.release().await;
            Ok(read?.map(|(mode, _identity)| mode))
        },
    )
    .await
}

#[cfg(test)]
mod tests;
