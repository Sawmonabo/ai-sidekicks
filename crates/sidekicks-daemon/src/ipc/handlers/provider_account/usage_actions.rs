//! Explicit usage actions on the sign-in that offered them. A default-account
//! change must never redirect a confirmation or its retry.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::provider::account::methods::{
    ProviderAccountUsageResetsList, ProviderAccountUsageResetsRedeem,
    ProviderAccountWorkspaceNotify, ProviderUsageAccount, ProviderUsageResetRequest,
    ProviderWorkspaceEmailRequest,
};
use sidekicks_contracts::provider::account::record::ProviderAccountHealthState;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::usage_actions::ProviderUsageActionLegs;
use sidekicks_provider::driver::contract::error::DriverError;
use tokio_util::sync::CancellationToken;

use super::ProviderAccountMethodSources;

/// Register the list, redemption and workspace owner actions. Fails on duplicate registration.
pub(super) fn register_usage_actions(
    registry: &mut MethodRegistryBuilder,
    sources: &Arc<ProviderAccountMethodSources>,
) -> Result<(), RegistrationError> {
    let list = Arc::clone(sources);
    registry.register::<ProviderAccountUsageResetsList, _>(
        move |target: ProviderUsageAccount, context: HandlerContext| {
            let sources = Arc::clone(&list);
            async move {
                on_sign_in(
                    &sources,
                    ProviderAccountUsageResetsList::DESCRIPTOR.method,
                    &context,
                    &target,
                    &(),
                    |legs, account, folders, (), cancel| legs.list(account, folders, cancel),
                )
                .await
            }
            .boxed()
        },
    )?;
    let notify = Arc::clone(sources);
    registry.register::<ProviderAccountWorkspaceNotify, _>(
        move |request: ProviderWorkspaceEmailRequest, context: HandlerContext| {
            let sources = Arc::clone(&notify);
            async move {
                on_sign_in(
                    &sources,
                    ProviderAccountWorkspaceNotify::DESCRIPTOR.method,
                    &context,
                    &request.account,
                    &request.kind,
                    |legs, account, folders, kind, cancel| {
                        legs.notify_workspace(account, folders, *kind, cancel)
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
                    &request,
                    |legs, account, folders, request, cancel| {
                        legs.redeem(account, folders, request, cancel)
                    },
                )
                .await
            }
            .boxed()
        },
    )
}

async fn on_sign_in<Request, T>(
    sources: &ProviderAccountMethodSources,
    method: &'static str,
    context: &HandlerContext,
    target: &ProviderUsageAccount,
    request: &Request,
    act: impl for<'a> FnOnce(
        &'a dyn ProviderUsageActionLegs,
        &'a RegisteredAccount,
        &'a ProviderAccountFolders,
        &'a Request,
        &'a CancellationToken,
    ) -> BoxFuture<'a, Result<T, DriverError>>,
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
        .and_then(|legs| legs.usage_action_legs())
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
        .usage_action_folders(id)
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
    let answer = act(legs, &account, &folders, request, &context.cancellation).await;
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
        "This sign-in can’t use that option. Check the account and try again.",
        RefusalCode::ProviderAccountNotAuthenticated,
    )
    .into()
}
