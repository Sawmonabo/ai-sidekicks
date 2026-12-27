//! The hosted account's sign-in, public identity and verified device operations.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::account::methods::{AccountNameUpdate, AccountRead};
use sidekicks_contracts::account::sign_in::{
    AccountDelete, AccountPasskeyList, AccountPasskeyRemove, AccountSignIn,
    AccountSignInAttemptCancel, AccountSignInAttemptCancelResponse, AccountSignInCodeSubmit,
    AccountSignInCodeSubmitResponse, AccountSignInLink, AccountSignInSubscribe, AccountSignOut,
};
use sidekicks_contracts::device::{
    ControlPlaneCall, ControlPlaneSubscribe, DeviceStatementApply, DeviceTrustedList,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::relay::RelayRepin;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_ipc::stream::latest_value::watch_changes;

use crate::hosted_account::HostedSignIn;

/// Register account and device operations. Refuse a duplicate method.
pub(crate) fn register(
    registry: &mut MethodRegistryBuilder,
    account: Arc<HostedSignIn>,
) -> Result<(), RegistrationError> {
    let read = Arc::clone(&account);
    registry.register::<AccountRead, _>(move |_, context| {
        let account = Arc::clone(&read);
        async move { account.read_account(context.cancellation).await }.boxed()
    })?;
    let rename = Arc::clone(&account);
    registry.register::<AccountNameUpdate, _>(move |request, context| {
        let account = Arc::clone(&rename);
        async move { account.rename(request, &context.cancellation).await }.boxed()
    })?;
    let list = Arc::clone(&account);
    registry.register::<AccountPasskeyList, _>(move |request, context| {
        let account = Arc::clone(&list);
        async move { account.list_passkeys(request, context.cancellation).await }.boxed()
    })?;
    let remove = Arc::clone(&account);
    registry.register::<AccountPasskeyRemove, _>(move |request, context| {
        let account = Arc::clone(&remove);
        async move { account.remove_passkey(request, &context.cancellation).await }.boxed()
    })?;
    let trusted = Arc::clone(&account);
    registry.register::<DeviceTrustedList, _>(move |_, context| {
        let account = Arc::clone(&trusted);
        async move {
            account
                .trusted_devices(context.origin, context.cancellation)
                .await
        }
        .boxed()
    })?;
    let apply = Arc::clone(&account);
    registry.register::<DeviceStatementApply, _>(move |request, context| {
        let account = Arc::clone(&apply);
        async move {
            account
                .apply_statements(context.origin, request, &context.cancellation)
                .await
        }
        .boxed()
    })?;
    let repin = Arc::clone(&account);
    registry.register::<RelayRepin, _>(move |request, context| {
        let account = Arc::clone(&repin);
        async move {
            if !context.origin.is_local() {
                return Err(DomainError::new(
                    "Change the relay key on this computer.",
                    RefusalCode::AuthCallerRefused,
                )
                .into());
            }
            account.repin(request.spki_hash, context.cancellation).await
        }
        .boxed()
    })?;
    let sign_in = Arc::clone(&account);
    registry.register::<AccountSignIn, _>(move |request, context| {
        let account = Arc::clone(&sign_in);
        async move { account.sign_in(request, &context.cancellation).await }.boxed()
    })?;
    let link = Arc::clone(&account);
    registry.register::<AccountSignInLink, _>(move |request, context| {
        let account = Arc::clone(&link);
        async move {
            account.require_local(&context.origin)?;
            account.link_machine(request, &context.cancellation).await?;
            Ok(EmptyPayload {})
        }
        .boxed()
    })?;
    let submit = Arc::clone(&account);
    registry.register::<AccountSignInCodeSubmit, _>(move |request, context| {
        let account = Arc::clone(&submit);
        async move {
            Ok(AccountSignInCodeSubmitResponse {
                status: context
                    .cancellation
                    .run_until_cancelled(account.submit(request))
                    .await
                    .ok_or(HandlerError::Canceled)?,
            })
        }
        .boxed()
    })?;
    let cancel = Arc::clone(&account);
    registry.register::<AccountSignInAttemptCancel, _>(move |request, context| {
        let account = Arc::clone(&cancel);
        async move {
            Ok(AccountSignInAttemptCancelResponse {
                status: context
                    .cancellation
                    .run_until_cancelled(account.cancel(request.attempt_id))
                    .await
                    .ok_or(HandlerError::Canceled)?,
            })
        }
        .boxed()
    })?;
    let calls = Arc::clone(&account);
    registry.register::<ControlPlaneCall, _>(move |request, context| {
        let account = Arc::clone(&calls);
        async move {
            account
                .forward(&context.origin, request, &context.cancellation)
                .await
        }
        .boxed()
    })?;
    let devices = Arc::clone(&account);
    registry.register_subscription::<ControlPlaneSubscribe, _>(
        move |_, context, subscription_id| {
            let account = Arc::clone(&devices);
            async move {
                let feed = context
                    .cancellation
                    .run_until_cancelled(account.subscribe_devices(&context.origin))
                    .await
                    .ok_or(HandlerError::Canceled)??;
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )?;
    let subscribe = Arc::clone(&account);
    registry.register_subscription::<AccountSignInSubscribe, _>(move |_, _, subscription_id| {
        let mut state = subscribe.subscribe();
        state.mark_changed();
        let feed = watch_changes(state, |value| std::future::ready(Ok(Some(value.account))));
        async move { Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed)) }.boxed()
    })?;
    let sign_out = Arc::clone(&account);
    registry.register::<AccountSignOut, _>(move |_, context| {
        let account = Arc::clone(&sign_out);
        async move {
            account.sign_out(&context.cancellation).await?;
            Ok(EmptyPayload {})
        }
        .boxed()
    })?;
    registry.register::<AccountDelete, _>(move |request, context| {
        let account = Arc::clone(&account);
        async move {
            account.delete(&request, &context.cancellation).await?;
            Ok(EmptyPayload {})
        }
        .boxed()
    })
}
