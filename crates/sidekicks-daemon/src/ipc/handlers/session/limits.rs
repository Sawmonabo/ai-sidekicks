//! Saves a person's session limits and attributes any resulting continue to that device.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::session::controls::methods::{
    SessionSpendLimitUpdate, SessionTokensPerRunUpdate,
};
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};

use crate::ipc::handlers::run::calling_person;
use crate::orchestration::budget_accountant::limits::{Change, LimitChanges};

/// Installs both mutations, refusing a duplicate method at startup.
pub(crate) fn register(
    registry: &mut MethodRegistryBuilder,
    changes: Arc<LimitChanges>,
) -> Result<(), RegistrationError> {
    let spend = Arc::clone(&changes);
    registry.register::<SessionSpendLimitUpdate, _>(move |request, context: HandlerContext| {
        let changes = Arc::clone(&spend);
        async move {
            let person = calling_person(&context, SessionSpendLimitUpdate::DESCRIPTOR.method)?;
            changes
                .update(
                    request.session_id,
                    Change::Spend(request.spend_limit_usd_micros),
                    person.device_id().clone(),
                )
                .await
        }
        .boxed()
    })?;
    registry.register::<SessionTokensPerRunUpdate, _>(move |request, context: HandlerContext| {
        let changes = Arc::clone(&changes);
        async move {
            let person = calling_person(&context, SessionTokensPerRunUpdate::DESCRIPTOR.method)?;
            changes
                .update(
                    request.session_id,
                    Change::Tokens(request.tokens_per_run),
                    person.device_id().clone(),
                )
                .await
        }
        .boxed()
    })
}
