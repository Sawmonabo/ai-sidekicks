//! Authorization to read a pasted credential survives a restart. The account lock covers
//! each change and the token lock excludes readers until its keychain and registry writes end.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use rusqlite::OptionalExtension;
use secrecy::SecretString;
use sidekicks_contracts::provider::account::record::{
    ProviderAccountHealthState, ProviderAccountId, ProviderAuthMode,
};
use sidekicks_std::keyed_lock::read_write::KeyedReadWriteLock;
use sidekicks_store::credential_store::SecretKeychain;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, WriteStatement, text_binding,
};
use sidekicks_store::database::stored_column::returned_integer;

use super::{
    AccountSettingsChange, HealthObservation, KNOWN_HEALTH_STATE_SQL, ProviderAccountRegistry,
    label_refusal_or_failure, refusal_or_failure, settings_statement,
};
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::token_custody::TokenCustodyError;

const READ_PENDING_SQL: &str = "SELECT token_replacement_pending FROM provider_accounts
   WHERE account_id = @account_id AND removal_intent = 0";

const BEGIN_REPLACEMENT_SQL: &str = "UPDATE provider_accounts SET token_replacement_pending = 1
   WHERE account_id = @account_id AND removal_intent = 0";

const ROLLBACK_REPLACEMENT_SQL: &str = "UPDATE provider_accounts SET token_replacement_pending = 0
   WHERE account_id = @account_id AND removal_intent = 0 AND token_replacement_pending = 1";

// A replaced token is a new credential for the same account, so its generation rises once here
// and the status read that admitted it is stored with it, never crossing the probe's rule again.
static RECORD_TOKEN_REPLACEMENT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET token_replacement_pending = 0,
         credential_generation = credential_generation + 1,
         health_state = @health_state,
         health_observed_at = @health_observed_at,
         known_health_state = COALESCE({KNOWN_HEALTH_STATE_SQL}, known_health_state),
         observed_auth_mode = @observed_auth_mode,
         logged_in_at = NULL,
         sign_in_needed_at_estimate = NULL,
         last_refresh_observed_at = NULL,
         limits_read_at = NULL,
         read_hold_rung = 0,
         read_held_until = NULL,
         reset_credits_available = NULL,
         updated_at = {DATABASE_NOW_SQL}
   WHERE account_id = @account_id AND removal_intent = 0 AND token_replacement_pending = 1"
    )
});

/// Shared by the provider reader and the observer so both authorize the same item.
pub(in crate::account) struct SealedTokens {
    reads: Arc<DatabaseReadPool>,
    /// Writers exclude token reads while replacing or deleting a credential.
    pub(in crate::account) access: KeyedReadWriteLock<ProviderAccountId>,
}

impl SealedTokens {
    /// Authorize reads against the same database as the account registry.
    pub(super) fn new(reads: Arc<DatabaseReadPool>) -> Self {
        Self {
            reads,
            access: KeyedReadWriteLock::new(),
        }
    }

    /// Only a settled, registered account can yield a value or confirmed absence.
    pub(in crate::account) async fn read(
        &self,
        keychain: &dyn SecretKeychain,
        account: &ProviderAccountId,
    ) -> Result<Option<SecretString>, TokenCustodyError> {
        let _read = self.access.read(account.clone()).await;
        let id = account.clone();
        let pending = self
            .reads
            .read(ReadLength::Short, move |connection| {
                connection
                    .prepare_cached(READ_PENDING_SQL)?
                    .query_row([id.as_str()], |row| row.get::<_, bool>(0))
                    .optional()?
                    .ok_or(ProviderAccountRegistryError::NotFound)
            })
            .await?;
        if pending {
            return Err(TokenCustodyError::ReplacementPending);
        }
        keychain
            .read(account.as_str())
            .await
            .map_err(TokenCustodyError::Unsealing)
    }
}

impl ProviderAccountRegistry {
    /// Block readers durably before the keychain changes. Return whether a verified rollback
    /// may restore access. An earlier unresolved attempt keeps access blocked on rollback.
    pub(in crate::account) async fn begin_token_replacement(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<bool, ProviderAccountRegistryError> {
        let results = self
            .write(vec![
                token_statement(READ_PENDING_SQL, account_id),
                token_statement(BEGIN_REPLACEMENT_SQL, account_id),
            ])
            .await?;
        Ok(returned_integer(&results[0].rows[0], 0)? == 0)
    }

    /// Restore authorization only after confirming the original settled item or its absence.
    pub(in crate::account) async fn restore_token_access(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<(), ProviderAccountRegistryError> {
        self.write(vec![token_statement(ROLLBACK_REPLACEMENT_SQL, account_id)])
            .await
            .map(drop)
    }

    /// Commit status, settings and generation together. A concurrent name conflict refuses
    /// the whole write, keeping the replacement pending until the caller restores the item.
    pub(in crate::account) async fn record_token_replacement(
        &self,
        account_id: &ProviderAccountId,
        change: &AccountSettingsChange,
        health: &HealthObservation,
        observed_auth_mode: ProviderAuthMode,
    ) -> Result<(), ProviderAccountRegistryError> {
        let statements = vec![
            settings_statement(account_id, change),
            WriteStatement {
                sql: Cow::Borrowed(RECORD_TOKEN_REPLACEMENT_SQL.as_str()),
                bindings: StatementBindings::Named(vec![
                    text_binding("@account_id", account_id.as_str()),
                    text_binding("@health_state", health.state.into()),
                    text_binding("@health_observed_at", health.observed_at.as_str()),
                    text_binding("@observed_auth_mode", observed_auth_mode.into()),
                    text_binding(
                        "@indeterminate",
                        ProviderAccountHealthState::Indeterminate.into(),
                    ),
                ]),
                expected_row_count: Some(1),
            },
        ];
        // The caller rolls back the keychain on write failure. Keep a read after commit separate.
        self.observed_auth_modes
            .write_and_forget(&self.writer, account_id, statements)
            .await
            .map(drop)
            .map_err(|error| match error.failed_statement() {
                Some((0, _)) => label_refusal_or_failure(error),
                _ => refusal_or_failure(error),
            })
    }
}

fn token_statement(sql: &'static str, account_id: &ProviderAccountId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(vec![text_binding("@account_id", account_id.as_str())]),
        expected_row_count: Some(1),
    }
}
