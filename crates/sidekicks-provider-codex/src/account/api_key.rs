//! The pasted API key of an account that signs in with one: read from where the daemon seals its
//! secrets and handed to the service of the account's home with Codex's
//! `account/login/start {type: "apiKey"}`, which keeps it in that service's memory alone. A key
//! re-supplied while that service runs is handed to it in place, Codex reloading the sign-in its
//! running conversations use, and to the switching service while it carries the account.

use std::sync::Arc;

use futures::future::join_all;
use secrecy::SecretString;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::ProviderAccountReader;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_std::port_registration::PortRegistration;

use crate::account::login::CodexLoginAccountParams;
use crate::app_server_protocol::ACCOUNT_LOGIN_START_METHOD;
use crate::service::home::CodexHomeKind;
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

/// The API key sealed for `provider_account_id`'s account, read through `provider_accounts`.
/// Refuses `provider.account.notAuthenticated` where none is sealed, and fails as the driver's own
/// error while no accounts reader is registered or the keychain refuses the read.
pub(crate) async fn read_codex_api_key(
    provider_accounts: &PortRegistration<Arc<dyn ProviderAccountReader>>,
    provider_account_id: &ProviderAccountId,
) -> Result<SecretString, CodexError> {
    provider_accounts
        .require_port()
        .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?
        .read_sealed_token(provider_account_id.clone())
        .await
        .map_err(|error| CodexError::Driver(DriverError::Internal(error)))?
        .ok_or_else(|| {
            CodexError::Driver(DriverError::from(DomainError::new(
                "The Codex account holds no API key to hand over",
                RefusalCode::ProviderAccountNotAuthenticated,
            )))
        })
}

/// Signs the service on `connection` in with `api_key`. Fails as the request does, Codex's
/// refusal of the key among them.
pub(crate) async fn log_in_with_api_key(
    connection: &CodexAppServerConnection,
    api_key: SecretString,
) -> Result<(), CodexError> {
    connection
        .request(
            ACCOUNT_LOGIN_START_METHOD,
            &CodexLoginAccountParams::ApiKey { api_key },
        )
        .await?;
    Ok(())
}

/// Hands a newly sealed key to this account's running services in every place. A stopped
/// service reads it at its next start, and a refusal fails the hand after the others finish.
pub(crate) async fn hand_resupplied_codex_key(
    registry: &CodexServiceRegistry,
    provider_account_id: &ProviderAccountId,
    api_key: &SecretString,
) -> Result<(), CodexError> {
    let services = registry.account_services(provider_account_id);
    join_all(services.iter().map(|service| async move {
        match &service.home().kind {
            CodexHomeKind::ApiKeyAccount(_) => {
                if let Some(connection) = connection_once_back(service).await {
                    settle_closed(log_in_with_api_key(&connection, api_key.clone()).await)?;
                }
            }
            CodexHomeKind::Switching if connection_once_back(service).await.is_some() => {
                settle_closed(
                    service
                        .dependencies()
                        .switching
                        .hand_resupplied_key(service, provider_account_id, api_key.clone())
                        .await,
                )?;
            }
            _ => {}
        }
        Ok(())
    }))
    .await
    .into_iter()
    .collect()
}

// The connection of `service` once it is no longer on its way back up; `None` where it is then not
// up, a service stopped or ended having no connection to hand anything on.
async fn connection_once_back(service: &CodexService) -> Option<Arc<CodexAppServerConnection>> {
    if service.is_coming_back() {
        service.when_back().await;
    }
    if !service.is_serving() {
        return None;
    }
    // Fails only once the service is down again, which leaves it as stopped.
    service.connection().ok()
}

// A hand's answer, where a connection that closed before the answer is no failure: the service's
// restart reads the sealed key.
fn settle_closed(handed: Result<(), CodexError>) -> Result<(), CodexError> {
    match handed {
        Err(error) if error.is_connection_closed() => Ok(()),
        handed => handed,
    }
}

#[cfg(test)]
mod tests;
