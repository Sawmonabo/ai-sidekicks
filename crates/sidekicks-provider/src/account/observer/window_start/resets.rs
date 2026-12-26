//! Provider reset times and the local checks that follow them.

use std::time::{Duration, SystemTime};

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::optional_text_column;

use crate::account::errors::ProviderAccountRegistryError;
use crate::account::observer::{ObserverShared, ladder};

// Let the provider roll over before checking. Wake bookings and paid usage keep the raw reset.
const RESET_DELAY: Duration = Duration::from_secs(3);

const SELECT_WINDOW_RESETS_SQL: &str = "SELECT COALESCE(windows.resets_at, windows.last_reset_at)
       FROM provider_account_usage_windows AS windows
       JOIN provider_accounts AS accounts USING (account_id)
      WHERE account_id = ?
        AND windows.observed_credential_generation = accounts.credential_generation";

const SELECT_WINDOW_START_SENT_SQL: &str = "
  SELECT window_start_sent_at
    FROM provider_accounts
   WHERE account_id = ? AND removal_intent = 0";

/// Only known resets on the current credential can schedule a wake or authorize a turn.
pub(super) struct AccountWindows {
    resets: Vec<jiff::Timestamp>,
    last_sent: Option<jiff::Timestamp>,
    pub(super) held_until: Option<WireInstant>,
}

impl AccountWindows {
    /// Read the current throttle hold and the resets alongside the account's last paid turn.
    /// Fails if the account or readings cannot be read.
    pub(super) async fn read(
        observer: &ObserverShared,
        id: &ProviderAccountId,
    ) -> Result<Self, ProviderAccountRegistryError> {
        let held_until =
            ladder::hold_in_force(&observer.registry, id, observer.wall_clock.now()).await?;
        let account_id = id.clone();
        observer
            .database_reads
            .read(ReadLength::Short, move |connection| {
                let snapshot = connection.unchecked_transaction()?;
                let last_sent = snapshot
                    .prepare_cached(SELECT_WINDOW_START_SENT_SQL)?
                    .query_row([account_id.as_str()], |row| {
                        optional_text_column(row, 0, WireInstant::try_from)
                    })
                    .optional()?
                    .ok_or(ProviderAccountRegistryError::NotFound)?;
                let resets = snapshot
                    .prepare_cached(SELECT_WINDOW_RESETS_SQL)?
                    .query_map([account_id.as_str()], |row| {
                        let reset = optional_text_column(row, 0, WireInstant::try_from)?;
                        Ok(reset.and_then(|reset| reset.timestamp()))
                    })?
                    .filter_map(Result::transpose)
                    .collect::<Result<_, rusqlite::Error>>()?;
                Ok(Self {
                    resets,
                    held_until,
                    last_sent: last_sent.and_then(|sent| sent.timestamp()),
                })
            })
            .await
    }

    fn checks(&self) -> impl Iterator<Item = jiff::Timestamp> {
        self.resets
            .iter()
            .filter(|reset| self.last_sent.is_none_or(|sent| sent < **reset))
            .filter_map(|reset| reset.checked_add(RESET_DELAY).ok())
    }

    /// The earliest overdue check can still authorize the turn if the clock moves back
    /// across a later reset.
    pub(super) fn due_at(&self, now: jiff::Timestamp) -> Option<jiff::Timestamp> {
        if self.held_until.is_some() {
            return None;
        }
        self.checks().filter(|check| *check <= now).min()
    }

    /// The next delayed local check, including during the delay after a reset.
    pub(super) fn next_check(&self, now: jiff::Timestamp) -> Option<SystemTime> {
        self.checks()
            .filter(|check| *check > now)
            .min()
            .map(SystemTime::from)
    }

    /// The original reset times that can still need a wake.
    pub(super) fn wake_resets(&self, now: jiff::Timestamp) -> impl Iterator<Item = SystemTime> {
        self.resets
            .iter()
            .filter(move |reset| **reset > now)
            .map(|reset| SystemTime::from(*reset))
    }
}
