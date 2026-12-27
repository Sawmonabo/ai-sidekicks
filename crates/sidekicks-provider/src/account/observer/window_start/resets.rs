//! Reported resets, delayed local checks and durable evidence of attempted starts.

use std::borrow::Cow;
use std::time::{Duration, SystemTime};

use jiff::Timestamp;
use rusqlite::types::Value;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{optional_text_column, text_column};

use crate::account::errors::ProviderAccountRegistryError;
use crate::account::observer::{ObserverShared, READ_BOUND, ladder};
use crate::account::registry::{RegisteredAccount, refusal_or_failure};
use crate::account::usage_turns::credential_generation_binding;
use crate::driver::contract::account::WindowScope;

// Let the provider roll over before checking. Wakes and coalescing keep the raw reset.
const RESET_DELAY: Duration = Duration::from_secs(3);

const SELECT_WINDOW_RESETS_SQL: &str = "
  SELECT w.limit_id, IFNULL(w.window_mins, w.label), COALESCE(w.resets_at, w.last_reset_at),
         a.last_sent
    FROM provider_account_usage_windows w
    JOIN provider_accounts p USING (account_id)
    LEFT JOIN provider_account_window_attempts a
      ON a.account_id = w.account_id AND a.credential_generation = p.credential_generation
     AND a.limit_id = w.limit_id AND a.window_key = IFNULL(w.window_mins, w.label)
   WHERE w.account_id = ?1 AND p.removal_intent = 0 AND p.credential_generation = ?2
     AND w.observed_credential_generation = p.credential_generation
     AND COALESCE(w.resets_at, w.last_reset_at) IS NOT NULL
   ORDER BY w.limit_id, IFNULL(w.window_mins, w.label)";

// Match the exact reading again on the writer. A push, replacement or another
// attempt can invalidate the whole batch before any driver sees the receipt.
const RESERVE_SQL: &str = "
  INSERT INTO provider_account_window_attempts
    (account_id, credential_generation, limit_id, window_key, last_sent)
  SELECT w.account_id, p.credential_generation, w.limit_id, IFNULL(w.window_mins, w.label), @sent
    FROM provider_account_usage_windows w JOIN provider_accounts p USING (account_id)
   WHERE w.account_id = @id AND p.removal_intent = 0 AND p.credential_generation = @generation
     AND w.observed_credential_generation = p.credential_generation
     AND w.limit_id = @limit AND IFNULL(w.window_mins, w.label) = @key
     AND COALESCE(w.resets_at, w.last_reset_at) = @reset
  ON CONFLICT (account_id, limit_id, window_key) DO UPDATE
     SET last_sent = excluded.last_sent
   WHERE credential_generation = excluded.credential_generation AND last_sent IS @previous";

const REMOVE_SQL: &str = "
  DELETE FROM provider_account_window_attempts
   WHERE account_id = @id AND credential_generation = @generation
     AND limit_id = @limit AND window_key = @key AND last_sent = @sent";

const RESTORE_SQL: &str = "
  UPDATE provider_account_window_attempts SET last_sent = @previous
   WHERE account_id = @id AND credential_generation = @generation
     AND limit_id = @limit AND window_key = @key AND last_sent = @sent";

struct Reset {
    limit_id: String,
    key: Value,
    scope: WindowScope,
    reported: WireInstant,
    at: Timestamp,
    last_sent: Option<WireInstant>,
}

/// Only known resets on the selected credential can authorize a wake or a turn.
pub(super) struct AccountWindows {
    resets: Vec<Reset>,
    pub(super) held_until: Option<WireInstant>,
}

/// A home serializes the turn and releases only its own definitely unsent attempts.
pub(super) struct Reservation {
    pub(super) scope: WindowScope,
    earliest: Option<Timestamp>,
    next: Option<Timestamp>,
    release: Vec<WriteStatement>,
}

impl AccountWindows {
    /// Read the current throttle hold and the last attempt at each reported window.
    /// Fails if the account or readings cannot be read.
    pub(super) async fn read(
        observer: &ObserverShared,
        account: &RegisteredAccount,
    ) -> Result<Self, ProviderAccountRegistryError> {
        let id = account.account_id.clone();
        let generation = i64::from(account.credential_generation);
        let auth = account.observed_auth_mode;
        let held_until =
            ladder::hold_in_force(&observer.registry, &id, observer.wall_clock.now()).await?;
        let legs = observer.window_turn_legs.get(&account.provider).cloned();
        observer
            .database_reads
            .read(ReadLength::Short, move |connection| {
                let resets = connection
                    .prepare_cached(SELECT_WINDOW_RESETS_SQL)?
                    .query_map((id.as_str(), generation), |row| {
                        let limit_id: String = row.get(0)?;
                        let Some(scope) = legs
                            .as_ref()
                            .and_then(|legs| legs.window_scope(auth, &limit_id))
                        else {
                            return Ok(None);
                        };
                        let reported = text_column(row, 2, WireInstant::try_from)?;
                        let Some(at) = reported.timestamp() else {
                            return Ok(None);
                        };
                        Ok(Some(Reset {
                            limit_id,
                            key: row.get(1)?,
                            scope,
                            reported,
                            at,
                            last_sent: optional_text_column(row, 3, WireInstant::try_from)?,
                        }))
                    })?
                    .filter_map(Result::transpose)
                    .collect::<Result<_, rusqlite::Error>>()?;
                Ok(Self { resets, held_until })
            })
            .await
    }

    // A clock rollback can put a paid reset in the future again. Skip it for both
    // wake bookings and local checks without dropping a later unpaid reset.
    fn unpaid_resets(&self) -> impl Iterator<Item = &Reset> {
        self.resets.iter().filter(|reset| {
            reset
                .last_sent
                .as_ref()
                .is_none_or(|sent| sent.timestamp().is_some_and(|sent| sent < reset.at))
        })
    }

    fn checks(&self) -> impl Iterator<Item = (&Reset, Timestamp)> {
        self.unpaid_resets()
            .filter_map(|reset| Some((reset, reset.at.checked_add(RESET_DELAY).ok()?)))
    }

    /// The earliest overdue check on a credential free of a throttle hold.
    pub(super) fn due_at(&self, now: Timestamp) -> Option<Timestamp> {
        if self.held_until.is_some() {
            return None;
        }
        self.checks()
            .map(|(_, check)| check)
            .filter(|check| *check <= now)
            .min()
    }

    /// The next delayed local check, including during the delay after a reset.
    pub(super) fn next_check(&self, now: Timestamp) -> Option<SystemTime> {
        self.checks()
            .map(|(_, check)| check)
            .filter(|check| *check > now)
            .min()
            .map(SystemTime::from)
    }

    /// The original reset times that can still need a wake.
    pub(super) fn wake_resets(&self, now: Timestamp) -> impl Iterator<Item = SystemTime> {
        self.unpaid_resets()
            .filter(move |reset| reset.at > now)
            .map(|reset| SystemTime::from(reset.at))
    }

    /// Reserve only windows this turn can reach. The regular pasted-token probe
    /// has its own purpose and uses the ordinary model even without a due reset.
    /// Fails on a write error. A superseded reading withdraws the admission.
    pub(super) async fn reserve(
        &self,
        observer: &ObserverShared,
        account: &RegisteredAccount,
        scheduled: bool,
        account_only: bool,
    ) -> Result<Option<Reservation>, ProviderAccountRegistryError> {
        let started = observer.wall_clock.now();
        let sent = ladder::wire_instant(started);
        let now = ladder::timestamp(started);
        let mut earliest = None;
        let mut scope = WindowScope::Account;
        if scheduled {
            if self.held_until.is_some() {
                return Ok(None);
            }
            // A scoped request can also open an ordinary meter. Never let
            // a general probe stand in for a different model's weekly quota.
            let Some((reset, check)) = self
                .checks()
                .filter(|(reset, check)| {
                    *check <= now && (!account_only || reset.scope == WindowScope::Account)
                })
                .min_by_key(|(reset, check)| (reset.scope == WindowScope::Account, *check))
            else {
                return Ok(None);
            };
            scope = reset.scope.clone();
            earliest = Some(check);
        }
        let mut next: Option<Timestamp> = None;
        let mut reserve = Vec::new();
        let mut release = Vec::new();
        // Even a paid health check with no known windows needs a durable reservation.
        if observer.token_limits_legs_of(account).is_some() {
            // Until settlement, cover even a crash at the last possible handoff.
            let latest = ladder::wire_instant(started + READ_BOUND);
            let bindings = vec![
                text_binding("@id", account.account_id.as_str()),
                credential_generation_binding("@generation", account.credential_generation),
                text_binding("@sent", latest.as_str()),
                nullable_text_binding(
                    "@previous",
                    account
                        .token_check_pending_at
                        .as_ref()
                        .map(WireInstant::as_str),
                ),
            ];
            reserve.push(WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE provider_accounts SET token_check_pending_at = @sent
                     WHERE account_id = @id AND credential_generation = @generation
                       AND removal_intent = 0 AND token_check_pending_at IS @previous",
                ),
                bindings: StatementBindings::Named(bindings.clone()),
                expected_row_count: Some(1),
            });
            release.push(WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE provider_accounts SET token_check_pending_at = @previous
                     WHERE account_id = @id AND credential_generation = @generation
                       AND token_check_pending_at = @sent",
                ),
                bindings: StatementBindings::Named(bindings),
                expected_row_count: None,
            });
        }
        for reset in self
            .unpaid_resets()
            .filter(|reset| reset.scope == WindowScope::Account || reset.scope == scope)
        {
            if reset.at > now {
                next = Some(next.map_or(reset.at, |at| at.min(reset.at)));
                continue;
            }
            earliest = earliest.max(Some(reset.at));
            let mut bindings = vec![
                text_binding("@id", account.account_id.as_str()),
                credential_generation_binding("@generation", account.credential_generation),
                text_binding("@limit", &reset.limit_id),
                (Cow::Borrowed("@key"), reset.key.clone()),
                text_binding("@sent", sent.as_str()),
            ];
            let mut claim = bindings.clone();
            claim.push(text_binding("@reset", reset.reported.as_str()));
            claim.push(nullable_text_binding(
                "@previous",
                reset.last_sent.as_ref().map(WireInstant::as_str),
            ));
            reserve.push(WriteStatement {
                sql: Cow::Borrowed(RESERVE_SQL),
                bindings: StatementBindings::Named(claim),
                expected_row_count: Some(1),
            });
            let sql = if let Some(previous) = &reset.last_sent {
                bindings.push(text_binding("@previous", previous.as_str()));
                RESTORE_SQL
            } else {
                REMOVE_SQL
            };
            release.push(WriteStatement {
                sql: Cow::Borrowed(sql),
                bindings: StatementBindings::Named(bindings),
                expected_row_count: None,
            });
        }
        if !reserve.is_empty()
            && let Err(error) = observer.database_writer.write(reserve).await
        {
            if error.refused_statement_index().is_some() {
                observer
                    .windows
                    .withdraw_window(&account.account_id, Some(account.credential_generation));
                return Ok(None);
            }
            return Err(ProviderAccountRegistryError::Write(error));
        }
        Ok(Some(Reservation {
            scope,
            earliest,
            next,
            release,
        }))
    }
}

impl Reservation {
    /// The original batch must still cover exactly the resets passed at handoff.
    pub(super) fn valid_at(&self, now: Timestamp) -> bool {
        self.earliest.is_none_or(|at| now >= at) && self.next.is_none_or(|at| now < at)
    }

    /// Restore the previous marks only after sealing the driver receipt against
    /// a delayed launch. Fails if the batch cannot be released.
    pub(super) async fn release(
        &self,
        observer: &ObserverShared,
    ) -> Result<(), ProviderAccountRegistryError> {
        if !self.release.is_empty() {
            observer
                .database_writer
                .write(self.release.clone())
                .await
                .map_err(refusal_or_failure)?;
        }
        Ok(())
    }
}
