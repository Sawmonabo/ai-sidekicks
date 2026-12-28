//! Read the terminal identity only for local settings. Overlapping requests share the
//! provider read until it finishes or the last caller cancels. Never cache a login.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::{BoxFuture, WeakShared};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::provider::account::methods::{
    ProviderAccountDiscover, ProviderAccountDiscoverResponse,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::ProviderRequest;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_provider::driver::contract::account::{ObservedAccountIdentity, ProviderObserveLegs};
use sidekicks_std::mutex_lock::lock;

use super::ProviderAccountMethodSources;

// Includes installation selection, service startup and the provider's status request.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(20);
type PendingRead = WeakShared<BoxFuture<'static, Option<ObservedAccountIdentity>>>;

/// Register the local status query. Fails if the method was already registered.
pub(super) fn register_discovery(
    registry: &mut MethodRegistryBuilder,
    sources: &Arc<ProviderAccountMethodSources>,
) -> Result<(), RegistrationError> {
    let sources = Arc::clone(sources);
    let pending = Arc::new(Mutex::new(HashMap::<ProviderId, PendingRead>::new()));
    registry.register::<ProviderAccountDiscover, _>(
        move |request: ProviderRequest, context: HandlerContext| {
            let sources = Arc::clone(&sources);
            let pending = Arc::clone(&pending);
            async move {
                if !context.called_on_this_machine(
                    ProviderAccountDiscover::DESCRIPTOR.method,
                    &sources.machine_device_id,
                )? {
                    return Err(DomainError::new(
                        "Check terminal sign-in on this computer",
                        RefusalCode::ProviderAccountPermissionDenied,
                    )
                    .into());
                }
                let provider = request.provider;
                sources.providers.lookup(&provider)?;
                let Some(legs) = sources
                    .account_legs
                    .get(&provider)
                    .and_then(|legs| Arc::clone(legs).observe_legs())
                else {
                    return Ok(ProviderAccountDiscoverResponse::Unavailable {});
                };
                let read = {
                    let mut reads = lock(&pending);
                    if let Some(read) = reads.get(&provider).and_then(PendingRead::upgrade)
                        && read.peek().is_none()
                    {
                        read
                    } else {
                        let read = read_identity(legs).boxed().shared();
                        let weak = read.downgrade().expect("an unpolled read is still pending");
                        reads.insert(provider.clone(), weak);
                        read
                    }
                };
                let Some(identity) = read.await else {
                    return Ok(ProviderAccountDiscoverResponse::Unavailable {});
                };
                Ok(sources
                    .accounts
                    .match_terminal_identity(provider, identity)
                    .await?)
            }
            .boxed()
        },
    )
}

async fn read_identity(legs: Arc<dyn ProviderObserveLegs>) -> Option<ObservedAccountIdentity> {
    match tokio::time::timeout(DISCOVERY_TIMEOUT, legs.terminal_identity()).await {
        Ok(Ok(identity)) => return identity,
        // The provider's diagnostic can contain private profile fields.
        Ok(Err(_)) => tracing::debug!("Terminal sign-in status unavailable"),
        Err(_) => tracing::debug!("Terminal sign-in status timed out"),
    }
    None
}
