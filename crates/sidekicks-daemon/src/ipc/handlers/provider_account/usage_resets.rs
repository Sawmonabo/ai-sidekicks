//! Explicit usage resets on the sign-in that offered them. A default-account
//! change must never redirect a confirmation or its retry.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::provider::account::methods::{
    ProviderAccountUsageResetsList, ProviderAccountUsageResetsRedeem, ProviderUsageResetAccount,
    ProviderUsageResetRequest,
};
use sidekicks_contracts::provider::account::record::ProviderAccountHealthState;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::usage_resets::ProviderUsageResetLegs;
use sidekicks_provider::driver::contract::error::DriverError;

use super::ProviderAccountMethodSources;

/// Register the detailed list separately from redemption. Fails on duplicate registration.
pub(super) fn register_usage_resets(
    registry: &mut MethodRegistryBuilder,
    sources: &Arc<ProviderAccountMethodSources>,
) -> Result<(), RegistrationError> {
    let list = Arc::clone(sources);
    registry.register::<ProviderAccountUsageResetsList, _>(
        move |target: ProviderUsageResetAccount, context: HandlerContext| {
            let sources = Arc::clone(&list);
            async move {
                on_sign_in(
                    &sources,
                    ProviderAccountUsageResetsList::DESCRIPTOR.method,
                    &context,
                    &target,
                    async |legs, account, folders| {
                        legs.list(account, folders, &context.cancellation).await
                    },
                )
                .await
            }
            .boxed()
        },
    )?;
    let sources = Arc::clone(sources);
    registry.register::<ProviderAccountUsageResetsRedeem, _>(
        move |request: ProviderUsageResetRequest, context: HandlerContext| {
            let sources = Arc::clone(&sources);
            async move {
                on_sign_in(
                    &sources,
                    ProviderAccountUsageResetsRedeem::DESCRIPTOR.method,
                    &context,
                    &request.account,
                    async |legs, account, folders| {
                        legs.redeem(account, folders, &request, &context.cancellation)
                            .await
                    },
                )
                .await
            }
            .boxed()
        },
    )
}

async fn on_sign_in<T>(
    sources: &ProviderAccountMethodSources,
    method: &'static str,
    context: &HandlerContext,
    target: &ProviderUsageResetAccount,
    act: impl AsyncFnOnce(
        &dyn ProviderUsageResetLegs,
        &RegisteredAccount,
        &ProviderAccountFolders,
    ) -> Result<T, DriverError>,
) -> Result<T, HandlerError> {
    let device = context.calling_device(method)?;
    let id = &target.account_id;
    let _home = tokio::select! {
        biased;
        () = context.cancellation.cancelled() => return Err(HandlerError::Canceled),
        held = sources.home_lock.hold_after_sign_in(id) => held?,
    };
    let account = sources.accounts.read(id.clone()).await?;
    let legs = sources
        .account_legs
        .get(&account.provider)
        .and_then(|legs| legs.usage_reset_legs())
        .ok_or_else(ineligible)?;
    if account.credential_generation != target.credential_generation
        || account.observed_auth_mode != Some(legs.auth_mode())
        || !account
            .health
            .as_ref()
            .is_some_and(|health| health.state == ProviderAccountHealthState::Authenticated)
    {
        return Err(ineligible());
    }
    let folders = sources
        .observer
        .usage_reset_folders(id)
        .await?
        .ok_or_else(|| {
            DomainError::new(
                "Usage checks are paused. Try again later.",
                RefusalCode::ProviderUnavailable,
            )
        })?;
    if context.cancellation.is_cancelled() {
        return Err(HandlerError::Canceled);
    }
    let answer = act(legs, &account, &folders).await;
    let publication = sources.accounts.publication().await;
    let current = publication.read(id.clone()).await?;
    if !account.same_payer_as(&current) {
        return Err(ineligible());
    }
    if current.reset_credits_available != account.reset_credits_available {
        sources.publisher.publish_change(method, &device, &current);
    }
    answer.map_err(HandlerError::from)
}

fn ineligible() -> HandlerError {
    DomainError::new(
        "This sign-in can’t redeem usage resets. Check the account and try again.",
        RefusalCode::ProviderAccountNotAuthenticated,
    )
    .into()
}
