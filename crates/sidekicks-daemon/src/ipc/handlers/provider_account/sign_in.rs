//! `provider.account.signIn`, `provider.account.signInCode.submit` and
//! `provider.account.signInAttempt.cancel`: the provider's own sign-in brokered for a person, its
//! pasted code and its cancel. The sign-in's progress goes out on the subscription's stream.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::provider::account::methods::{
    ProviderAccountSignIn, ProviderAccountSignInAttemptCancel, ProviderAccountSignInCodeSubmit,
};
use sidekicks_contracts::provider::account::sign_in::{
    ProviderAccountSignInAttemptCancelRequest, ProviderAccountSignInCodeSubmitRequest,
    ProviderAccountSignInCodeSubmitResponse,
};
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::account::sign_in::SignInOrigin;

use super::ProviderAccountMethodSources;

/// Registers the three verbs: `signIn` tells the broker whether this machine's own device or
/// another one called, which bounds the arm. A cancel can also report the outcome
/// of an attempt that finished first. Fails when a verb is already registered.
pub(super) fn register_provider_account_sign_in(
    registry: &mut MethodRegistryBuilder,
    sources: &Arc<ProviderAccountMethodSources>,
) -> Result<(), RegistrationError> {
    let starting = Arc::clone(sources);
    registry.register_ordered::<ProviderAccountSignIn, _, _, _>(
        move |context, request| {
            let origin = if context.called_on_this_machine(
                ProviderAccountSignIn::DESCRIPTOR.method,
                &starting.machine_device_id,
            )? {
                SignInOrigin::ThisMachine
            } else {
                SignInOrigin::AnotherDevice
            };
            let opening = starting.sign_in.start_on_connection(
                request.clone(),
                origin,
                context.cancellation.clone(),
                context.after_reply.when_written(),
            )?;
            Ok((opening, context.cancellation.clone()))
        },
        |(opening, cancellation)| {
            async move {
                Ok(cancellation
                    .run_until_cancelled(opening)
                    .await
                    .ok_or(HandlerError::Canceled)??)
            }
            .boxed()
        },
    )?;
    let submitting = Arc::clone(sources);
    registry.register::<ProviderAccountSignInCodeSubmit, _>(
        move |request: ProviderAccountSignInCodeSubmitRequest, context: HandlerContext| {
            let sources = Arc::clone(&submitting);
            async move {
                context.calling_device(ProviderAccountSignInCodeSubmit::DESCRIPTOR.method)?;
                let status = sources
                    .sign_in
                    .submit_code(&request.attempt_id, request.code)
                    .await?;
                Ok(ProviderAccountSignInCodeSubmitResponse { status })
            }
            .boxed()
        },
    )?;
    let canceling = Arc::clone(sources);
    registry.register::<ProviderAccountSignInAttemptCancel, _>(
        move |request: ProviderAccountSignInAttemptCancelRequest, context: HandlerContext| {
            let sources = Arc::clone(&canceling);
            async move {
                context.calling_device(ProviderAccountSignInAttemptCancel::DESCRIPTOR.method)?;
                Ok(sources.sign_in.cancel(&request.attempt_id).await?)
            }
            .boxed()
        },
    )
}
