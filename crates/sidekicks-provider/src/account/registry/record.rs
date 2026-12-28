//! A registered account as its row reads, and as `provider.account.*` sends it: the stored columns
//! the registry owns, the identity its provider last reported, and the provider's memory import.
//! Only an undecided account goes without the time its health was observed.

use std::borrow::Cow;
use std::io;
use std::sync::LazyLock;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Row};
use sidekicks_contracts::place::{Place, WindowsPlace};
use sidekicks_contracts::provider::account::methods::ProviderAccountDiscoverResponse;
use sidekicks_contracts::provider::account::record::{
    ObservedHealthState, ObservedProviderAccount, ProviderAccount, ProviderAccountHealthState,
    ProviderAccountId, ProviderAuthMode, UndecidedHealthState, UndecidedProviderAccount,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::list::UniqueList;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::database::writer::messages::WriteRead;

use super::{HealthObservation, ProviderAccountRegistry, RegisteredAccount, StoredValueRefused};
use crate::account::credential_home::CredentialHome;
use crate::account::credential_home::marks::{MarkedHome, clear_minted_mark, pending_mint};
use crate::account::errors::ProviderAccountRegistryError;
use crate::driver::contract::account::ObservedAccountIdentity;

/// A pending replacement keeps the previous reading for rollback, but it cannot
/// establish the health of the item now in the keychain.
pub(in crate::account) const ACCOUNT_HEALTH_SQL: &str =
    "CASE WHEN token_replacement_pending = 0 THEN health_state END";

// An account whose removal has begun is no longer read as registered.
static ACCOUNT_COLUMNS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT account_id, provider, credential_home_path, credential_generation, billing_mode,
         is_default, {ACCOUNT_HEALTH_SQL},
         CASE WHEN token_replacement_pending = 0 THEN health_observed_at END,
         observed_auth_mode, display_label,
         observed_account_email, observed_account_plan, observed_account_org_id,
         observed_account_org_name, logged_in_at, last_refresh_observed_at,
         (SELECT outcome FROM provider_memory_imports WHERE provider = provider_accounts.provider),
         distribution_homes,
         sign_in_needed_at_estimate, credential_home_identity,
         CASE WHEN token_replacement_pending = 0 THEN reset_credits_available END,
         CASE WHEN token_replacement_pending = 0 THEN limits_read_at END,
         CASE WHEN token_replacement_pending = 0 THEN token_check_pending_at END,
         CASE WHEN token_replacement_pending = 0 THEN token_check_read_at END
    FROM provider_accounts
   WHERE removal_intent = 0"
    )
});

/// The order the registry lists accounts in, oldest first, which also picks the account a removed
/// current account's mark passes to.
pub(super) const ACCOUNT_ORDER_SQL: &str = "ORDER BY created_at, account_id";

static SELECT_ACCOUNTS_SQL: LazyLock<String> =
    LazyLock::new(|| format!("{} {ACCOUNT_ORDER_SQL}", *ACCOUNT_COLUMNS_SQL));

static SELECT_PROVIDER_ACCOUNTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{} AND provider = ? {ACCOUNT_ORDER_SQL}",
        *ACCOUNT_COLUMNS_SQL
    )
});

static SELECT_ACCOUNT_SQL: LazyLock<String> =
    LazyLock::new(|| format!("{} AND account_id = ?", *ACCOUNT_COLUMNS_SQL));

impl ProviderAccountRegistry {
    /// Compare the terminal identity with saved subscriptions of this provider, including
    /// signed-out registrations. Only a registry read can fail. No login or selection changes.
    pub async fn match_terminal_identity(
        &self,
        provider: ProviderId,
        identity: ObservedAccountIdentity,
    ) -> Result<ProviderAccountDiscoverResponse, ProviderAccountRegistryError> {
        use ProviderAccountDiscoverResponse::{Ambiguous, Candidate, Matched};

        let (Some(email), Some(org_id)) = (&identity.email, &identity.org_id) else {
            return Ok(Ambiguous {});
        };
        let mut matched = None;
        for account in self.list(Some(provider)).await? {
            if account.observed_auth_mode != Some(ProviderAuthMode::OauthSubscription) {
                continue;
            }
            // A partial identity might be this login. Never infer its workspace from a label,
            // another account, or the current default.
            match account.observed_identity.same_user_and_workspace(&identity) {
                Some(false) => {}
                Some(true) if matched.is_none() => matched = Some(account.account_id),
                Some(true) | None => return Ok(Ambiguous {}),
            }
        }
        Ok(match matched {
            Some(provider_account_id) => Matched {
                provider_account_id,
            },
            None => Candidate {
                email: email.clone(),
                org_id: org_id.clone(),
                org_name: identity.org_name,
                plan: identity.plan,
            },
        })
    }

    /// Finish a pending replacement before another account change takes the row.
    pub(in crate::account) async fn recover_registered_home(
        &self,
        account: &RegisteredAccount,
    ) -> Result<CredentialHome, ProviderAccountRegistryError> {
        let data = self.data_folder.clone();
        let id = account.account_id.clone();
        match run_on_blocking_thread(move || pending_mint(&data, &id)).await? {
            Some(prior) => self.reconcile_minted_home(&prior).await,
            None => Ok(account.credential_home.clone()),
        }
    }

    /// Reconcile an interrupted registration or recreation before admitting a new
    /// sign-in. Retire only an unfinished, positively identified preparation. A
    /// missing replacement leaves the prior row eligible for a fresh attempt.
    pub async fn reconcile_minted_home(
        &self,
        marked: &MarkedHome,
    ) -> Result<CredentialHome, ProviderAccountRegistryError> {
        let account = self.read(marked.account_id.clone()).await?;
        let descriptor = self.provider_descriptor(&account.provider);
        let data = self.data_folder.clone();
        let selected = marked.clone();
        let registered = account.credential_home;
        let provider = account.provider;
        let (home, change) = run_on_blocking_thread(move || {
            if provider != selected.provider
                || registered.path().as_os_str() != selected.home.path().as_os_str()
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let held = selected.check_recovery(&data, descriptor)?;
            let previous = registered.identity()?;
            if registered == selected.home {
                return Ok((registered, None));
            }
            if selected.replaces() != Some(previous) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let Some(held) = held else {
                return Ok((registered, None));
            };
            if !selected.needs_sign_out() {
                selected.retire_preparation(&data, descriptor, &held)?;
                return Ok((registered, None));
            }
            let current = selected.home.identity()?.to_stored()?;
            Ok((selected.home, Some((previous.to_stored()?, current, held))))
        })
        .await?;
        if let Some((previous, current, _held)) = change {
            let path = marked.home.path().to_str().ok_or_else(|| {
                ProviderAccountRegistryError::CredentialHome(io::ErrorKind::InvalidData.into())
            })?;
            self.write(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE provider_accounts SET credential_home_identity = @current
                     WHERE account_id = @id AND provider = @provider AND removal_intent = 0
                       AND credential_home_path = @path AND credential_home_identity = @previous",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@id", marked.account_id.as_str()),
                    text_binding("@provider", marked.provider.as_str()),
                    text_binding("@path", path),
                    text_binding("@previous", &previous),
                    text_binding("@current", &current),
                ]),
                expected_row_count: Some(1),
            }])
            .await?;
        }
        let data = self.data_folder.clone();
        let marked = marked.clone();
        run_on_blocking_thread(move || {
            let present = marked.check_recovery(&data, descriptor)?.is_some();
            if present && marked.needs_sign_out() && marked.home != home {
                return Err(io::ErrorKind::InvalidData.into());
            }
            clear_minted_mark(&data, &marked)?;
            Ok(home)
        })
        .await
        .map_err(Into::into)
    }
}

impl ObservedAccountIdentity {
    /// Compare identities from the same provider. Missing fields cannot prove a match,
    /// but a different known address or workspace rules one out.
    pub fn same_user_and_workspace(&self, other: &Self) -> Option<bool> {
        let emails = self.email.as_ref().zip(other.email.as_ref());
        let workspaces = self.org_id.as_ref().zip(other.org_id.as_ref());
        if emails.is_some_and(|(a, b)| !a.as_str().eq_ignore_ascii_case(b.as_str()))
            || workspaces.is_some_and(|(a, b)| a != b)
        {
            return Some(false);
        }
        (emails.is_some() && workspaces.is_some()).then_some(true)
    }

    /// The identity fields a provider supplied at sign-in or on a limits read.
    pub(in crate::account) fn bindings(&self) -> Vec<(Cow<'static, str>, Value)> {
        vec![
            nullable_text_binding("@email", self.email.as_ref().map(FreeFormText::as_str)),
            nullable_text_binding("@plan", self.plan.as_ref().map(FreeFormText::as_str)),
            nullable_text_binding("@org_id", self.org_id.as_ref().map(FreeFormText::as_str)),
            nullable_text_binding(
                "@org_name",
                self.org_name.as_ref().map(FreeFormText::as_str),
            ),
        ]
    }
}

/// Every registered account, or `provider`'s alone, oldest first.
pub(super) fn query_accounts(
    connection: &Connection,
    provider: Option<&ProviderId>,
) -> Result<Vec<RegisteredAccount>, ProviderAccountRegistryError> {
    let accounts = match provider {
        Some(provider) => connection
            .prepare_cached(&SELECT_PROVIDER_ACCOUNTS_SQL)?
            .query_map([provider.as_str()], read_account)?
            .collect::<Result<_, _>>()?,
        None => connection
            .prepare_cached(&SELECT_ACCOUNTS_SQL)?
            .query_map([], read_account)?
            .collect::<Result<_, _>>()?,
    };
    Ok(accounts)
}

/// Reads one account, returning `None` if absent or being removed. Fails on a database error.
pub fn query_registered_account(
    connection: &Connection,
    account_id: &ProviderAccountId,
) -> rusqlite::Result<Option<RegisteredAccount>> {
    connection
        .prepare_cached(&SELECT_ACCOUNT_SQL)?
        .query_row([account_id.as_str()], read_account)
        .optional()
}

// Every account the write changed must still be registered in its own savepoint.
pub(super) fn read_written_account(
    reader: &WriteRead<'_>,
    account_id: &str,
) -> rusqlite::Result<RegisteredAccount> {
    reader.query_row(&SELECT_ACCOUNT_SQL, [account_id], read_account)
}

impl RegisteredAccount {
    /// Match the sign-in selected before entering the home and provider queues.
    /// A default or billing change does not change the sign-in.
    pub fn same_payer_as(&self, other: &Self) -> bool {
        self.account_id == other.account_id
            && self.provider == other.provider
            && self.credential_generation == other.credential_generation
            && self.credential_home == other.credential_home
            && self.observed_auth_mode == other.observed_auth_mode
    }

    /// The account as `provider.account.*` sends it: an observed health state with its time, or
    /// `indeterminate` with the time where one was observed. Login estimates never decide health.
    pub fn to_provider_account(&self) -> ProviderAccount {
        macro_rules! account_arm {
            ($arm:ident { $($health:tt)* }) => {
                $arm {
                    account_id: self.account_id.clone(),
                    provider: self.provider.clone(),
                    display_label: self.display_label.clone(),
                    credential_generation: self.credential_generation,
                    billing_mode: self.billing_mode,
                    observed_account_email: self.observed_identity.email.clone(),
                    observed_account_org_id: self.observed_identity.org_id.clone(),
                    observed_account_org_name: self.observed_identity.org_name.clone(),
                    observed_account_plan: self.observed_identity.plan.clone(),
                    is_default: self.is_default,
                    home_places: (!self.distribution_homes.is_empty()).then(|| {
                        let mut places = vec![Place::Windows(WindowsPlace::Value)];
                        places.extend(self.distribution_homes.places().cloned().map(Place::Wsl));
                        UniqueList::new(places).expect("a home list always starts with Windows")
                    }),
                    $($health)*
                    observed_auth_mode: self.observed_auth_mode,
                    signed_in_at: self.signed_in_at.clone(),
                    last_refresh_observed_at: self.last_refresh_observed_at.clone(),
                    limits_read_at: self.limits_read_at.clone(),
                    sign_in_needed_at_estimate: self.sign_in_needed_at_estimate.clone(),
                    reset_credits_available: self.reset_credits_available,
                    memory_import: self.memory_import.clone(),
                }
            };
        }
        let observed = self.health.as_ref().and_then(|health| {
            let state = match health.state {
                ProviderAccountHealthState::Authenticated => ObservedHealthState::Authenticated,
                ProviderAccountHealthState::ReauthRequired => ObservedHealthState::ReauthRequired,
                ProviderAccountHealthState::HomeMissing => ObservedHealthState::HomeMissing,
                ProviderAccountHealthState::Indeterminate => return None,
            };
            Some((state, health.observed_at.clone()))
        });
        match observed {
            Some((health_state, health_observed_at)) => {
                ProviderAccount::Observed(account_arm!(ObservedProviderAccount {
                    health_state,
                    health_observed_at,
                }))
            }
            None => ProviderAccount::Undecided(account_arm!(UndecidedProviderAccount {
                health_state: UndecidedHealthState::Indeterminate,
                health_observed_at: self
                    .health
                    .as_ref()
                    .map(|health| health.observed_at.clone()),
            })),
        }
    }
}

fn read_account(row: &Row<'_>) -> rusqlite::Result<RegisteredAccount> {
    let health_state: Option<ProviderAccountHealthState> =
        optional_text_column(row, 6, closed_word)?;
    let health_observed_at = optional_text_column(row, 7, WireInstant::try_from)?;
    Ok(RegisteredAccount {
        account_id: text_column(row, 0, |text| {
            ProviderAccountId::new(text).ok_or(StoredValueRefused("account id"))
        })?,
        provider: text_column(row, 1, |text| {
            ProviderId::new(text).ok_or(StoredValueRefused("provider id"))
        })?,
        credential_home: CredentialHome::from_row(row, 2, 19)?,
        distribution_homes: text_column(row, 17, |value| serde_json::from_str(&value))?,
        credential_generation: super::credential_generation(3, row.get(3)?)?,
        billing_mode: text_column(row, 4, closed_word)?,
        is_default: row.get(5)?,
        // The table refuses a state without its time and a time without its state.
        health: health_state
            .zip(health_observed_at)
            .map(|(state, observed_at)| HealthObservation { state, observed_at }),
        observed_auth_mode: optional_text_column(row, 8, closed_word)?,
        display_label: optional_text_column(row, 9, FreeFormText::new)?,
        observed_identity: ObservedAccountIdentity {
            email: optional_text_column(row, 10, FreeFormText::new)?,
            plan: optional_text_column(row, 11, FreeFormText::new)?,
            org_id: optional_text_column(row, 12, FreeFormText::new)?,
            org_name: optional_text_column(row, 13, FreeFormText::new)?,
        },
        signed_in_at: optional_text_column(row, 14, WireInstant::try_from)?,
        sign_in_needed_at_estimate: optional_text_column(row, 18, WireInstant::try_from)?,
        last_refresh_observed_at: optional_text_column(row, 15, WireInstant::try_from)?,
        reset_credits_available: row.get(20)?,
        limits_read_at: optional_text_column(row, 21, WireInstant::try_from)?,
        token_check_pending_at: optional_text_column(row, 22, WireInstant::try_from)?,
        token_check_read_at: optional_text_column(row, 23, WireInstant::try_from)?,
        memory_import: optional_text_column(row, 16, |text| serde_json::from_str(&text))?,
    })
}
