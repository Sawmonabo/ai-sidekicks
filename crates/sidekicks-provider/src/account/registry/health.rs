//! Store an account's health and advance its credential generation once for
//! reauthentication, a reset or a deliberate probe crossing the sign-in boundary.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::types::{Type, Value};
use sidekicks_contracts::provider::account::record::{
    BillingMode, CredentialGeneration, ProviderAccountHealthState, ProviderAccountId,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, StatementResult, WriteStatement, nullable_text_binding,
    text_binding,
};

use super::{
    AccountAdmission, HealthObservation, HealthObserver, KNOWN_HEALTH_STATE_SQL, MintedAccount,
    ProviderAccountRegistry, RegisteredAccount, credential_generation, refusal_or_failure,
};
use crate::account::credential_home::SignOutOutcome;
use crate::account::errors::ProviderAccountRegistryError;
use crate::driver::contract::account::{ObservedAccountIdentity, ProviderSignInObservation};

// A crossing is judged against the last reading that told, never against one that could not, and
// a reading that cannot tell crosses nothing. `IS` compares a never-told NULL as not signed in, so
// a first signed-in reading crosses in. A selected generation means a completed login,
// which retires the previous credential even when its status cannot be read.
static RECORD_HEALTH_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET credential_generation = credential_generation
           + (@generation IS NOT NULL OR
              (@bumps_generation
               AND @health_state IS NOT @indeterminate
               AND ((known_health_state IS @authenticated) != (@health_state IS @authenticated)))),
         health_state = @health_state,
         health_observed_at = @health_observed_at,
         known_health_state = COALESCE({KNOWN_HEALTH_STATE_SQL}, known_health_state),
         observed_auth_mode = CASE WHEN @generation IS NULL THEN observed_auth_mode
                                   ELSE @observed_auth_mode END,
         reset_credits_available = CASE WHEN @health_state IN (@authenticated, @indeterminate)
                                        THEN reset_credits_available END,
         sign_in_needed_at_estimate = CASE WHEN @health_state IN (@authenticated, @indeterminate)
                                           THEN sign_in_needed_at_estimate END,
         updated_at = {DATABASE_NOW_SQL}
   WHERE account_id = @account_id AND removal_intent = 0
     AND (@observed_generation IS NULL OR credential_generation = @observed_generation)
     AND (NOT @paid OR token_check_pending_at IS NOT NULL)
     AND (@generation IS NULL OR (
          credential_generation = @generation AND provider = @provider
          AND credential_home_path = @home AND credential_home_identity = @identity
          AND observed_auth_mode IS @started_mode))
  RETURNING credential_generation"
    )
});

// A new identity replaces the entire previous reading. The editable label,
// billing mode and other local preferences still belong to this account.
const RECORD_SIGN_IN_SQL: &str = "
  UPDATE provider_accounts
     SET logged_in_at = @signed_in_at,
         sign_in_needed_at_estimate = @sign_in_needed_at_estimate,
         last_refresh_observed_at = NULL,
         limits_read_at = NULL,
         read_hold_rung = CASE WHEN @same_login THEN read_hold_rung ELSE 0 END,
         read_held_until = CASE WHEN @same_login THEN read_held_until END,
         reset_credits_available = NULL,
         observed_account_email = @email,
         observed_account_plan = @plan,
         observed_account_org_id = @org_id,
         observed_account_org_name = @org_name
   WHERE account_id = @account_id AND removal_intent = 0";

// A reset raises the generation whatever the stored state, so a reading from before it is stale.
static RECORD_HOME_RESET_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET credential_generation = credential_generation + 1,
         token_replacement_pending = CASE WHEN @health_state IS @indeterminate
                                          THEN token_replacement_pending ELSE 0 END,
         health_state = @health_state,
         health_observed_at = @health_observed_at,
         known_health_state = COALESCE({KNOWN_HEALTH_STATE_SQL}, known_health_state),
         logged_in_at = NULL,
         sign_in_needed_at_estimate = NULL,
         last_refresh_observed_at = NULL,
         limits_read_at = NULL,
         read_hold_rung = 0,
         read_held_until = NULL,
         reset_credits_available = NULL,
         updated_at = {DATABASE_NOW_SQL}
   WHERE account_id = @account_id AND removal_intent = 0
  RETURNING credential_generation"
    )
});

// The selected account, completion time and provider reading belong to the same flow.
struct Completion<'a> {
    account: &'a RegisteredAccount,
    completed_at: &'a WireInstant,
    sign_in: &'a ProviderSignInObservation,
}

impl ProviderAccountRegistry {
    /// Stores `observation` as `account_id`'s health pair and answers its generation after it: a
    /// [`HealthObserver::Probe`] observation crossing into or out of being signed in from the last
    /// reading that could tell raises it by one in the same statement, while one that cannot tell
    /// and a background one never move it. Fails with
    /// [`ProviderAccountRegistryError::NotFound`] for an account not registered or being removed;
    /// a failed write keeps neither the reading nor the rise.
    pub async fn record_health(
        &self,
        account_id: &ProviderAccountId,
        observation: &HealthObservation,
        observer: HealthObserver,
    ) -> Result<CredentialGeneration, ProviderAccountRegistryError> {
        self.write_health(account_id, observation, observer, None, None)
            .await
    }

    /// Store an observer reading only for its original sign-in. A paid answer keeps the
    /// reservation on a health crossing until the figures have also been recorded.
    /// Fail if the credential or reservation was lost, or either write fails.
    pub(in crate::account) async fn record_observer_health(
        &self,
        account: &RegisteredAccount,
        observation: &HealthObservation,
        observer: HealthObserver,
        paid: bool,
    ) -> Result<CredentialGeneration, ProviderAccountRegistryError> {
        self.write_health(
            &account.account_id,
            observation,
            observer,
            None,
            Some((
                account.credential_generation,
                paid && observation.state == ProviderAccountHealthState::Authenticated,
            )),
        )
        .await
    }

    /// Admits a browser login with its provider's identity and the time the flow finished.
    pub(in crate::account) async fn admit_sign_in(
        &self,
        minted: &MintedAccount,
        completed_at: &WireInstant,
        sign_in: &ProviderSignInObservation,
    ) -> Result<(), ProviderAccountRegistryError> {
        self.write_admission(
            minted,
            &AccountAdmission {
                display_label: None,
                billing_mode: BillingMode::Unknown,
                health: Some(sign_in.health.clone()),
                observed_auth_mode: sign_in.observed_auth_mode,
            },
            Some(sign_in_details(
                minted.account_id(),
                completed_at,
                sign_in,
                None,
            )),
        )
        .await
    }

    /// Keep the completion only while the same generation, account kind and home
    /// still own it. A successful login advances even an already signed-in account.
    pub(in crate::account) async fn record_sign_in(
        &self,
        account: &RegisteredAccount,
        completed_at: &WireInstant,
        sign_in: &ProviderSignInObservation,
    ) -> Result<CredentialGeneration, ProviderAccountRegistryError> {
        self.write_health(
            &account.account_id,
            &sign_in.health,
            HealthObserver::Probe,
            Some(Completion {
                account,
                completed_at,
                sign_in,
            }),
            None,
        )
        .await
    }

    async fn write_health(
        &self,
        account_id: &ProviderAccountId,
        observation: &HealthObservation,
        observer: HealthObserver,
        completion: Option<Completion<'_>>,
        reading: Option<(CredentialGeneration, bool)>,
    ) -> Result<CredentialGeneration, ProviderAccountRegistryError> {
        let paid = reading.is_some_and(|(_, paid)| paid);
        let login_details = completion.as_ref().map(|login| {
            sign_in_details(
                account_id,
                login.completed_at,
                login.sign_in,
                Some(&login.account.observed_identity),
            )
        });
        let observed_auth_mode = completion
            .as_ref()
            .and_then(|login| login.sign_in.observed_auth_mode);
        let original = completion.map(|login| login.account);
        let identity = original
            .map(|account| account.credential_home.identity()?.to_stored())
            .transpose()
            .map_err(ProviderAccountRegistryError::CredentialHome)?;
        let mut statements = vec![WriteStatement {
            sql: Cow::Borrowed(RECORD_HEALTH_SQL.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@account_id", account_id.as_str()),
                text_binding("@health_state", observation.state.into()),
                (
                    Cow::Borrowed("@observed_generation"),
                    reading.map_or(Value::Null, |(generation, _)| {
                        Value::Integer(generation.into())
                    }),
                ),
                (Cow::Borrowed("@paid"), Value::Integer(i64::from(paid))),
                (
                    Cow::Borrowed("@generation"),
                    original.map_or(Value::Null, |account| {
                        Value::Integer(account.credential_generation.into())
                    }),
                ),
                nullable_text_binding("@provider", original.map(|row| row.provider.as_str())),
                nullable_text_binding(
                    "@home",
                    original.and_then(|row| row.credential_home.path().to_str()),
                ),
                nullable_text_binding("@identity", identity.as_deref()),
                nullable_text_binding(
                    "@started_mode",
                    original
                        .and_then(|row| row.observed_auth_mode)
                        .map(<&'static str>::from),
                ),
                text_binding("@health_observed_at", observation.observed_at.as_str()),
                nullable_text_binding(
                    "@observed_auth_mode",
                    observed_auth_mode.map(<&'static str>::from),
                ),
                text_binding(
                    "@authenticated",
                    ProviderAccountHealthState::Authenticated.into(),
                ),
                text_binding(
                    "@indeterminate",
                    ProviderAccountHealthState::Indeterminate.into(),
                ),
                (
                    Cow::Borrowed("@bumps_generation"),
                    Value::Integer(i64::from(observer == HealthObserver::Probe)),
                ),
            ]),
            expected_row_count: Some(1),
        }];
        if paid {
            // The generation trigger retires the old sign-in's marks. In the same
            // transaction, protect this turn even if recording its windows later fails.
            statements.push(WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE provider_accounts SET token_check_pending_at = @at
                     WHERE account_id = @id AND removal_intent = 0",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@id", account_id.as_str()),
                    text_binding("@at", observation.observed_at.as_str()),
                ]),
                expected_row_count: Some(1),
            });
        }
        statements.extend(login_details);
        let results = match original {
            Some(_) => self
                .observed_auth_modes
                .write_and_forget(&self.writer, account_id, statements)
                .await
                .map_err(refusal_or_failure)?,
            None => self.write(statements).await?,
        };
        returned_generation(&results)
    }

    /// Advance the generation and publish only the provider's actual sign-out evidence.
    /// A missing account or one being removed returns [`ProviderAccountRegistryError::NotFound`].
    pub(in crate::account) async fn record_home_reset(
        &self,
        account_id: &ProviderAccountId,
        observed_at: &WireInstant,
        outcome: SignOutOutcome,
    ) -> Result<CredentialGeneration, ProviderAccountRegistryError> {
        let health = match outcome {
            SignOutOutcome::Confirmed => ProviderAccountHealthState::ReauthRequired,
            SignOutOutcome::Uncertain => ProviderAccountHealthState::Indeterminate,
        };
        let results = self
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(RECORD_HOME_RESET_SQL.as_str()),
                bindings: StatementBindings::Named(vec![
                    text_binding("@account_id", account_id.as_str()),
                    text_binding("@health_state", health.into()),
                    text_binding(
                        "@indeterminate",
                        ProviderAccountHealthState::Indeterminate.into(),
                    ),
                    text_binding("@health_observed_at", observed_at.as_str()),
                ]),
                expected_row_count: Some(1),
            }])
            .await?;
        returned_generation(&results)
    }
}

fn sign_in_details(
    account_id: &ProviderAccountId,
    completed_at: &WireInstant,
    sign_in: &ProviderSignInObservation,
    previous: Option<&ObservedAccountIdentity>,
) -> WriteStatement {
    let signed_in =
        (sign_in.health.state == ProviderAccountHealthState::Authenticated).then_some(sign_in);
    let unknown = ObservedAccountIdentity::default();
    let same_login = previous.zip(signed_in).is_some_and(|(previous, status)| {
        previous.same_user_and_workspace(&status.identity) == Some(true)
    });
    let mut bindings = signed_in
        .map_or(&unknown, |status| &status.identity)
        .bindings();
    bindings.extend([
        text_binding("@account_id", account_id.as_str()),
        (
            Cow::Borrowed("@same_login"),
            Value::Integer(i64::from(same_login)),
        ),
        nullable_text_binding("@signed_in_at", signed_in.map(|_| completed_at.as_str())),
        nullable_text_binding(
            "@sign_in_needed_at_estimate",
            signed_in
                .and_then(|status| status.sign_in_needed_at_estimate.as_ref())
                .map(WireInstant::as_str),
        ),
    ]);
    WriteStatement {
        sql: Cow::Borrowed(RECORD_SIGN_IN_SQL),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: Some(1),
    }
}

// The generation the health write returned.
fn returned_generation(
    results: &[StatementResult],
) -> Result<CredentialGeneration, ProviderAccountRegistryError> {
    let generation = results
        .first()
        .and_then(|result| result.rows.first())
        .and_then(|row| row.first());
    match generation {
        Some(Value::Integer(generation)) => credential_generation(0, *generation),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            0,
            other.map_or(Type::Null, Value::data_type),
            "the stored generation is no integer".into(),
        )),
    }
    .map_err(ProviderAccountRegistryError::Query)
}
