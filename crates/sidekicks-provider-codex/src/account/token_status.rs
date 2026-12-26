//! Codex's status read of a pasted API key: a service of the daemon's own, started for the one
//! read in a folder made for it under the data folder, handed the key with
//! `account/login/start {type: "apiKey"}` on the ephemeral store and asked `account/read`, so no
//! file in the account's home is opened or written.

use secrecy::SecretString;
use sidekicks_contracts::provider::account::record::ProviderAuthMode;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::contract::error::DriverError;

use crate::account::CodexAccountLegs;
use crate::account::api_key::log_in_with_api_key;
use crate::account::sign_in::read_signed_in_mode;
use crate::service::home::CodexHomeKind;
use crate::service::process::LaunchFolders;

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
    let folder = ReadFolder::create(
        &legs.dependencies.data_folder,
        guest
            .as_deref()
            .map(|home| (home, &legs.dependencies.spawner)),
        &CODEX_TOKEN_STATUS_FOLDER,
    )
    .await?;
    let folders = LaunchFolders::Read(folder.selection());
    let held = legs
        .registry
        .hold_read_service(folder, guest.as_ref(), CodexHomeKind::TokenStatusRead)
        .await?;
    let selected = &held;
    let read = selected
        .access(|service| async move {
            let connection = service.connection()?;
            log_in_with_api_key(&connection, &folders, token.clone()).await?;
            selected.verify().await?;
            read_signed_in_mode(&connection).await
        })
        .await;
    held.release().await?;
    Ok(read?.map(|(mode, _identity)| mode))
}

#[cfg(test)]
mod tests;
