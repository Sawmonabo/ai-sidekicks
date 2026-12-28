//! `provider.account.probe`: `Check now` on one account through the background observer, which
//! answers its last read while under a minute old and writes a new one as the probe.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::provider::account::methods::{
    ProviderAccountProbe, ProviderAccountProbeOutcome, ProviderAccountProbeRequest,
    ProviderAccountProbeResponse,
};
use sidekicks_contracts::provider::account::record::ProviderAccountHealthState;
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};

use sidekicks_provider::account::observer::AccountReadAnswer;
use sidekicks_provider::driver::contract::account::ProviderObservation;

use super::ProviderAccountMethodSources;

/// Registers `provider.account.probe`: the health the account holds once the observer's read is
/// stored, `indeterminate` before any was observed, refused as the observer and the registry
/// refuse. Fails the start when the method is already registered.
pub(super) fn register_provider_account_probe(
    registry: &mut MethodRegistryBuilder,
    sources: &Arc<ProviderAccountMethodSources>,
) -> Result<(), RegistrationError> {
    let sources = Arc::clone(sources);
    registry.register::<ProviderAccountProbe, _>(
        move |request: ProviderAccountProbeRequest, context: HandlerContext| {
            let sources = Arc::clone(&sources);
            async move {
                let device = context.calling_device(ProviderAccountProbe::DESCRIPTOR.method)?;
                let answer = sources
                    .observer
                    .check_now(request.account_id.clone())
                    .await?;
                let publication = sources.accounts.publication().await;
                let account = publication.read(request.account_id).await?;
                sources.publisher.publish_change(
                    ProviderAccountProbe::DESCRIPTOR.method,
                    &device,
                    &account,
                );
                drop(publication);
                let held_until = match &answer {
                    AccountReadAnswer::Held { until } => Some(until.clone()),
                    AccountReadAnswer::Read(_)
                    | AccountReadAnswer::RecentPaidCheck(_)
                    | AccountReadAnswer::NotNow { .. } => None,
                };
                let outcome = match answer {
                    AccountReadAnswer::Held { .. } => ProviderAccountProbeOutcome::Held,
                    AccountReadAnswer::RecentPaidCheck(generation) => {
                        if generation == Some(account.credential_generation) {
                            ProviderAccountProbeOutcome::Checked
                        } else {
                            ProviderAccountProbeOutcome::Unanswered
                        }
                    }
                    AccountReadAnswer::NotNow { .. } => ProviderAccountProbeOutcome::Busy,
                    AccountReadAnswer::Read(reading) => match reading.observation {
                        Some(
                            ProviderObservation::SignInGone { .. }
                            | ProviderObservation::Figures(_),
                        ) => ProviderAccountProbeOutcome::Checked,
                        Some(ProviderObservation::OutOfScope) => {
                            ProviderAccountProbeOutcome::Unavailable
                        }
                        Some(
                            ProviderObservation::Throttled { .. }
                            | ProviderObservation::SignInRefusedBeforeAnswer
                            | ProviderObservation::Unanswered,
                        )
                        | None => ProviderAccountProbeOutcome::Unanswered,
                    },
                };
                Ok(ProviderAccountProbeResponse {
                    outcome,
                    held_until,
                    health_state: account
                        .health
                        .as_ref()
                        .map_or(ProviderAccountHealthState::Indeterminate, |health| {
                            health.state
                        }),
                    credential_generation: account.credential_generation,
                    account_id: account.account_id,
                })
            }
            .boxed()
        },
    )
}
