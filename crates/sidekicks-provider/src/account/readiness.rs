//! Each provider's readiness to start a run, derived from the registry's stored rows alone: the
//! provider's current account resolved as run admission resolves it, that account's stored health
//! reported verbatim, and the one remedy its state calls for. It starts no process, looks at no
//! folder and opens no credential file, so a surface may read it as often as it likes; whether a
//! home is missing is the stored observation's word, never a fresh look.

use sidekicks_contracts::provider::account::record::readiness::{
    LookAgainRemedyKind, ProviderCredentialRemedy, ProviderLookAgainRemedy, ProviderReadiness,
    ProviderRegisterRemedy, RegisterRemedyKind,
};
use sidekicks_contracts::provider::account::record::{
    ProviderAccountHealthState, ProviderAccountId,
};
use sidekicks_contracts::provider::id::ProviderId;

use crate::account::registry::RegisteredAccount;

/// One readiness entry for each of `providers`, in their order, from `accounts`, the registered
/// accounts as the registry lists them; an account of a provider not named is passed over. A
/// provider with accounts always has one current, which the entry reads.
pub fn derive_provider_readiness(
    providers: &[ProviderId],
    accounts: &[RegisteredAccount],
) -> Vec<ProviderReadiness> {
    providers
        .iter()
        .map(|provider| {
            accounts
                .iter()
                .find(|account| &account.provider == provider && account.is_default)
                .map_or_else(
                    || ProviderReadiness::NoAccount {
                        provider: provider.clone(),
                        resolved_account_id: None,
                        observed_at: None,
                        remedy: ProviderRegisterRemedy {
                            kind: RegisterRemedyKind::Value,
                            provider: provider.clone(),
                        },
                    },
                    derive_account_readiness,
                )
        })
        .collect()
}

/// The readiness of `account` as its provider's resolved one: its stored health as the arm, with
/// the remedy that arm calls for; an account never observed is undecided.
pub fn derive_account_readiness(account: &RegisteredAccount) -> ProviderReadiness {
    let provider = account.provider.clone();
    let resolved_account_id = account.account_id.clone();
    let Some(health) = &account.health else {
        return ProviderReadiness::Indeterminate {
            provider,
            remedy: look_again(&resolved_account_id),
            resolved_account_id,
            observed_at: None,
        };
    };
    let observed_at = Some(health.observed_at.clone());
    match health.state {
        ProviderAccountHealthState::Authenticated => ProviderReadiness::Authenticated {
            provider,
            resolved_account_id: Some(resolved_account_id),
            observed_at,
        },
        ProviderAccountHealthState::ReauthRequired => ProviderReadiness::ReauthRequired {
            provider,
            remedy: credential_remedy(account),
            resolved_account_id,
            observed_at,
        },
        ProviderAccountHealthState::HomeMissing => ProviderReadiness::HomeMissing {
            provider,
            remedy: credential_remedy(account),
            resolved_account_id,
            observed_at,
        },
        ProviderAccountHealthState::Indeterminate => ProviderReadiness::Indeterminate {
            provider,
            remedy: look_again(&resolved_account_id),
            resolved_account_id,
            observed_at,
        },
    }
}

/// How `account` gets its credential back, its sign-in gone or its home missing alike: a token or
/// API-key account by a fresh token pasted in, every other account through the provider's sign-in.
pub fn credential_remedy(account: &RegisteredAccount) -> ProviderCredentialRemedy {
    let account_id = account.account_id.clone();
    if account.has_pasted_credential() {
        ProviderCredentialRemedy::PasteToken { account_id }
    } else {
        ProviderCredentialRemedy::SignIn { account_id }
    }
}

fn look_again(account_id: &ProviderAccountId) -> ProviderLookAgainRemedy {
    ProviderLookAgainRemedy {
        kind: LookAgainRemedyKind::Value,
        account_id: account_id.clone(),
    }
}

#[cfg(test)]
mod tests;
