use ProviderAccountHealthState::{Authenticated, HomeMissing, ReauthRequired};
use sidekicks_contracts::provider::account::record::readiness::{
    ProviderCredentialRemedy, ProviderReadiness, ProviderRegisterRemedy, RegisterRemedyKind,
};
use sidekicks_contracts::provider::account::record::{
    BillingMode, CredentialGeneration, ProviderAccountHealthState, ProviderAccountId,
    ProviderAuthMode,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::instant::WireInstant;

use super::derive_provider_readiness;
use crate::account::credential_home::CredentialHome;
use crate::account::registry::{HealthObservation, HomePlacements, RegisteredAccount};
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
        distribution_homes: HomePlacements::default(),
        provider: provider(provider_id),
        credential_home: CredentialHome::at(format!("/data/accounts/{id}").into()),
        credential_generation: CredentialGeneration::new(1).expect("a test generation"),
        billing_mode: BillingMode::Subscription,
        is_default,
        health: health.map(|state| HealthObservation {
            state,
            observed_at: observed_at(),
        }),
        observed_auth_mode,
        display_label: None,
        observed_identity: ObservedAccountIdentity::default(),
        signed_in_at: None,
        sign_in_needed_at_estimate: None,
        last_refresh_observed_at: None,
        limits_read_at: None,
        token_check_pending_at: None,
        token_check_read_at: None,
        reset_credits_available: None,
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

// A token or API-key account is pointed at a fresh token, its home gone or its sign-in gone alike,
// never at a sign-in it cannot run; a provider's entry reads its current account alone. Killed by
// a home-missing token account given the sign-in, and by an account not current read.
#[test]
fn readiness_points_a_token_account_at_a_fresh_token_or_the_provider_at_registering() {
    let accounts = [
        row("alpha", "a1", false, Some(Authenticated), None),
        row(
            "alpha",
            "a2",
            true,
            Some(HomeMissing),
            Some(ProviderAuthMode::ApiKey),
        ),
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
            ProviderReadiness::HomeMissing {
                provider: provider("alpha"),
                resolved_account_id: account_id("a2"),
                observed_at: Some(observed_at()),
                remedy: ProviderCredentialRemedy::PasteToken {
                    account_id: account_id("a2")
                },
            },
            ProviderReadiness::ReauthRequired {
                provider: provider("beta"),
                resolved_account_id: account_id("b1"),
                observed_at: Some(observed_at()),
                remedy: ProviderCredentialRemedy::PasteToken {
                    account_id: account_id("b1")
                },
            },
            no_account("gamma"),
        ]
    );
}
