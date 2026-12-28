//! Record quota windows for the observed login. A complete account read confirms all
//! stored readings even when nothing changed. Partial reads and turns refresh only the
//! meters they report. A paid turn also settles the durable check reservation.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use rusqlite::types::Value;
use sidekicks_contracts::event::usage::UsageRateLimitUpdatedPayload;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, PROVIDER_QUOTA_DEFAULT_LIMIT_ID, ProviderAccountId,
    ProviderAccountNotification, ProviderAccountUsageWindow,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeSignedInt;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};

use crate::account::errors::ProviderAccountRegistryError;
use crate::account::observer::window_store::query_usage_windows;
use crate::account::observer::{ObserverShared, ProviderAccountObserverError, log_read_failure};
use crate::account::registry::{RegisteredAccount, refusal_or_failure};
use crate::account::usage_turns::credential_generation_binding;
use crate::driver::contract::account::ProviderAccountFigures;
use crate::port::usage_sink::{QuotaCoverage, QuotaCredential, QuotaReport};

// A partial reading can supply an initial hint. It must never erase a prior identity
// or combine fields from different provider replies.
static RECORD_READ_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET limits_read_at = COALESCE(@read_at, limits_read_at),
         token_check_read_at = @token_read_at,
         token_check_pending_at = NULL,
         observed_account_email = CASE WHEN @replace_identity THEN @email
                                       ELSE observed_account_email END,
         observed_account_plan = COALESCE(@plan, observed_account_plan),
         observed_account_org_id = CASE WHEN @replace_identity THEN @org_id
                                        ELSE observed_account_org_id END,
         observed_account_org_name = CASE WHEN @replace_identity THEN @org_name
                                          ELSE observed_account_org_name END,
         last_refresh_observed_at = COALESCE(@refreshed_at, last_refresh_observed_at),
         updated_at = {DATABASE_NOW_SQL}
   WHERE account_id = @account_id AND credential_generation = @generation AND removal_intent = 0"
    )
});

impl ObserverShared {
    /// Records `figures` under the generation returned by the health write: its windows as the
    /// account's whole set, or as a partial set where a turn read them, then the read's time and
    /// what it reported of the account on its row. A whole set is published here. A partial
    /// set goes out through the committed push. Fails on a window write or read, and with
    /// [`crate::account::errors::ProviderAccountRegistryError::NotFound`] for an account no longer
    /// registered.
    pub(super) async fn store_figures(
        &self,
        account: &RegisteredAccount,
        generation: CredentialGeneration,
        figures: &ProviderAccountFigures,
        read_at: &WireInstant,
    ) -> Result<(), ProviderAccountObserverError> {
        let paid = self.token_limits_legs_of(account).is_some();
        let coverage = if paid {
            QuotaCoverage::Sparse
        } else {
            figures.coverage
        };
        let mut windows = figures.windows.clone();
        let mut recorded = None;
        if coverage == QuotaCoverage::Whole
            && let Some(filing) = self
                .legs
                .get(&account.provider)
                .and_then(|legs| legs.quota_filing())
        {
            let prepared = filing
                .prepare(
                    account.account_id.clone(),
                    account.credential_generation,
                    windows,
                )
                .await;
            windows = prepared.windows;
            recorded = Some(prepared.recorded);
        }
        self.usage
            .record_quota_windows(
                account.provider.clone(),
                account.account_id.clone(),
                QuotaReport {
                    credential: QuotaCredential::Generation(generation),
                    coverage,
                    windows,
                },
            )
            .await
            .map_err(ProviderAccountObserverError::WindowsNotRecorded)?;
        if let Some(recorded) = recorded {
            recorded();
        }
        let previous = &account.observed_identity;
        let identity = &figures.identity;
        let replace_identity = (previous.email.is_none() && previous.org_id.is_none())
            || (identity.email.is_some() && identity.org_id.is_some());
        let mut bindings = identity.bindings();
        bindings.extend([
            text_binding("@account_id", account.account_id.as_str()),
            credential_generation_binding("@generation", generation),
            (
                Cow::Borrowed("@replace_identity"),
                Value::Integer(i64::from(replace_identity)),
            ),
            // A sparse read says nothing about windows the provider omitted.
            nullable_text_binding(
                "@read_at",
                (coverage == QuotaCoverage::Whole).then_some(read_at.as_str()),
            ),
            nullable_text_binding("@token_read_at", paid.then_some(read_at.as_str())),
            nullable_text_binding(
                "@refreshed_at",
                figures.refreshed_at.as_ref().map(WireInstant::as_str),
            ),
        ]);
        self.database_writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(RECORD_READ_SQL.as_str()),
                bindings: StatementBindings::Named(bindings),
                expected_row_count: Some(1),
            }])
            .await
            .map_err(refusal_or_failure)?;
        if coverage.replaces_set() {
            let _publication = self.registry.publication().await;
            self.publish_windows(&account.account_id, |_| true).await?;
        }
        Ok(())
    }

    /// Publish the committed projection under the same hold as sign-in and removal.
    /// A push can move timers and withdraw an unsent start, never request another turn.
    /// Fails on a registry or quota read or when scheduling has stopped.
    pub(super) async fn publish_push(
        self: &Arc<Self>,
        updated: &UsageRateLimitUpdatedPayload,
    ) -> Result<(), ProviderAccountObserverError> {
        let publication = self.registry.publication().await;
        let id = &updated.provider_account_id;
        let account = match publication.read(id.clone()).await {
            Ok(account) => account,
            Err(ProviderAccountRegistryError::NotFound) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if account.provider != updated.provider
            || account.credential_generation != updated.credential_generation
        {
            return Ok(());
        }
        // An unrelated display read failure must not leave a redundant start authorized.
        let armed = self.arm_windows(&account).await;
        let published = self
            .publish_windows(id, |window| matches_push(window, updated))
            .await;
        drop(publication);
        Arc::clone(self).spawn_wake_update();
        if let Err(error) = published {
            if let Err(failure) = armed {
                log_read_failure(&failure);
            }
            return Err(error.into());
        }
        armed.map(drop)
    }

    /// Publish selected committed windows under the account publication lock.
    /// Fails when the stored windows cannot be read.
    pub(super) async fn publish_windows(
        &self,
        id: &ProviderAccountId,
        mut include: impl FnMut(&ProviderAccountUsageWindow) -> bool,
    ) -> Result<(), ProviderAccountRegistryError> {
        let account_id = id.clone();
        let windows = self
            .database_reads
            .read(ReadLength::Short, move |reader| {
                query_usage_windows(reader, None, Some(&account_id))
                    .map_err(ProviderAccountRegistryError::from)
            })
            .await?;
        for window in windows {
            if !include(&window) {
                continue;
            }
            self.publisher
                .publish(ProviderAccountNotification::UsageWindowUpdated {
                    account_id: window.account_id.clone(),
                    window,
                });
        }
        Ok(())
    }
}

// The projection's key is the length, or the label when no length was supplied.
fn matches_push(
    window: &ProviderAccountUsageWindow,
    updated: &UsageRateLimitUpdatedPayload,
) -> bool {
    let limit = updated
        .limit_id
        .as_ref()
        .map_or(PROVIDER_QUOTA_DEFAULT_LIMIT_ID, |id| id.as_str());
    window.observed_credential_generation == updated.credential_generation
        && window.limit_id.as_str() == limit
        && window.window_mins.map(|mins| mins.get().cast_signed())
            == updated.window_mins.map(SafeSignedInt::get)
        && (updated.window_mins.is_some() || window.label == updated.label)
}
