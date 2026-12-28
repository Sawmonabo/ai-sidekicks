//! Compare every participating login and its usage figures in the transaction that
//! moves the mark. Observer writes may commit before their notification is published.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::Connection;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_binding, named_bindings, text_binding,
};

// Include missing windows, equal-timestamp replacements and newly eligible accounts.
// Use SQLite's same ordered representation on both connections.
const READ_QUOTA_SQL: &str = "
  SELECT json_group_array(json_array(
            a.account_id, a.credential_generation, a.token_replacement_pending,
            a.health_state, a.observed_auth_mode, a.observed_account_email,
            a.observed_account_org_id, a.limits_read_at, a.read_held_until,
            w.observed_credential_generation, w.observed_at, w.limit_id, w.label,
            w.window_mins, w.used_percent, w.resets_at
         ) ORDER BY a.account_id, w.limit_id, w.window_mins, w.label)
    FROM provider_accounts AS a
    LEFT JOIN provider_account_usage_windows AS w ON w.account_id = a.account_id
   WHERE a.provider = @provider AND a.removal_intent = 0
     AND a.account_id IN (SELECT value FROM json_each(@accounts))";

static GUARD_SQL: LazyLock<String> =
    LazyLock::new(|| format!("SELECT 1 WHERE ({READ_QUOTA_SQL}) = @snapshot"));

/// The evidence for one automatic selection, valid only while those rows still agree.
pub struct QuotaGuard(WriteStatement);

impl QuotaGuard {
    /// Capture the comparison in the same read transaction as candidate ranking.
    /// Fails if the registered accounts or their windows cannot be read.
    pub fn read(
        reader: &Connection,
        provider: &ProviderId,
        accounts: &[ProviderAccountId],
    ) -> rusqlite::Result<Self> {
        let mut bindings = vec![
            text_binding("@provider", provider.as_str()),
            json_list_binding("@accounts", &accounts),
        ];
        let snapshot: String = reader
            .prepare_cached(READ_QUOTA_SQL)?
            .query_row(named_bindings(&bindings).as_slice(), |row| row.get(0))?;
        bindings.push(text_binding("@snapshot", &snapshot));
        Ok(Self(WriteStatement {
            sql: Cow::Borrowed(GUARD_SQL.as_str()),
            bindings: StatementBindings::Named(bindings),
            expected_row_count: Some(1),
        }))
    }

    pub(super) fn statement(self) -> WriteStatement {
        self.0
    }
}
