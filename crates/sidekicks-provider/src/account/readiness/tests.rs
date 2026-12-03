use ProviderAccountHealthState::{Authenticated, ReauthRequired};
use sidekicks_contracts::provider::account::record::readiness::{
    ChooseCurrentRemedyKind, ProviderChooseCurrentRemedy, ProviderReadiness,
    ProviderRegisterRemedy, ProviderSignInExpiredRemedy, RegisterRemedyKind,
};
use sidekicks_contracts::provider::account::record::{
    BillingMode, CredentialGeneration, ProviderAccountHealthState, ProviderAccountId,
    ProviderAuthMode,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::list::BoundedVec;

use super::derive_provider_readiness;
use crate::account::credential_home::CredentialHome;
use crate::account::registry::{HealthObservation, RegisteredAccount};
use crate::driver::contract::account::ObservedAccountIdentity;

const OBSERVED_AT: &str = "2026-10-29T12:00:00.000Z";

fn provider(id: &str) -> ProviderId {
    ProviderId::new(id.to_owned()).expect("a test provider id")
}

fn account_id(id: &str) -> ProviderAccountId {
    ProviderAccountId::new(id.to_owned()).expect("a test account id")
}

fn observed_at() -> WireInstant {
    WireInstant::try_from(OBSERVED_AT.to_owned()).expect("a test instant")
}

// A stored row as the registry lists it: `id` of `provider_id`, current or not, with its stored
// health (`None` never observed) and the mode its provider last reported.
fn row(
    provider_id: &str,
    id: &str,
    is_default: bool,
    health: Option<ProviderAccountHealthState>,
    observed_auth_mode: Option<ProviderAuthMode>,
) -> RegisteredAccount {
    RegisteredAccount {
        account_id: account_id(id),
        provider: provider(provider_id),
        credential_home: CredentialHome::from_stored(format!("/data/accounts/{id}")),
        credential_generation: CredentialGeneration::new(1).expect("a test generation"),
        billing_mode: BillingMode::Subscription,
        is_default,
        health: health.map(|state| HealthObservation {
            state,
            observed_at: observed_at(),
        }),
        probe_enabled: true,
        window_start_enabled: true,
        wake_for_window_start_enabled: false,
        observed_auth_mode,
        display_label: None,
        observed_identity: ObservedAccountIdentity::default(),
        signed_in_at: None,
        last_refresh_observed_at: None,
        memory_import: None,
    }
}

fn no_account(provider_id: &str) -> ProviderReadiness {
    ProviderReadiness::NoAccount {
        provider: provider(provider_id),
        resolved_account_id: None,
        observed_at: None,
        remedy: ProviderRegisterRemedy {
            kind: RegisterRemedyKind::Value,
            provider: provider(provider_id),
        },
    }
}

#[test]
fn readiness_guides_the_person_to_choose_an_account_or_replace_a_token() {
    let accounts = [
        row("alpha", "a1", false, Some(Authenticated), None),
        row("alpha", "a2", false, Some(Authenticated), None),
        row(
            "beta",
            "b1",
            true,
            Some(ReauthRequired),
            Some(ProviderAuthMode::OauthToken),
        ),
    ];
    let readiness = derive_provider_readiness(
        &[provider("alpha"), provider("beta"), provider("gamma")],
        &accounts,
    );

    assert_eq!(
        readiness,
        [
            ProviderReadiness::NoCurrent {
                provider: provider("alpha"),
                resolved_account_id: None,
                observed_at: None,
                remedy: ProviderChooseCurrentRemedy {
                    kind: ChooseCurrentRemedyKind::Value,
                    candidate_account_ids: BoundedVec::new(vec![
                        account_id("a1"),
                        account_id("a2")
                    ])
                    .expect("two candidates"),
                },
            },
            ProviderReadiness::ReauthRequired {
                provider: provider("beta"),
                resolved_account_id: account_id("b1"),
                observed_at: Some(observed_at()),
                remedy: ProviderSignInExpiredRemedy::PasteToken {
                    account_id: account_id("b1")
                },
            },
            no_account("gamma"),
        ]
    );
}
