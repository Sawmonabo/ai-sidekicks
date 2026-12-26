//! The window start: a provider counts each usage window from the first message after its reset,
//! so while nobody works the window's clock stands still. At an account's reset the daemon spends
//! one smallest turn there, in a throwaway process outside every session, so the new window runs
//! from then.
//!
//! - Every stored window counts, of every length: one is closed when its reset has passed or none
//!   is stored, and one whose reset lies ahead is running.
//! - A closed window is started when the account's last window-start turn came at or after its
//!   reset. A missing reset never re-arms a window. One turn covers every closed window and its
//!   time is written on the account's row in the write of its usage row, so a restart or a second
//!   trigger spends no second turn on one reset.
//! - It is looked at on the timer armed for the account's earliest reset ahead, re-armed at each
//!   look, at the observer's start, at an account's registration, at each wake of the machine and
//!   after each limits read.
//! - It runs only under the machine's freshness and window switches, and never while a
//!   turn is live on the account, a turn that starts the window itself, nor on a login or a home
//!   gone. A pasted token uses its own limits read for the turn and restarts its cadence.
//! - With wakes enabled, each distinct reset gets a wake one minute ahead. A booking is
//!   canceled when the switch or its parent is off or its last account lets go.
//! - The windows are read before the home is taken, so a look that finds none closed never holds
//!   it; the turn runs under the account's home lock, the windows read again there, joined by any
//!   look while it runs, and one at a time on a provider whose processes run one at a time.

use std::ops::ControlFlow;
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, SystemTime};

use futures::FutureExt as _;
use rusqlite::OptionalExtension as _;
use sidekicks_contracts::machine::settings::MachineSettings;
use sidekicks_contracts::provider::account::record::{
    ProviderAccountHealthState, ProviderAccountId,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, WriteStatement, text_binding,
};
use sidekicks_store::database::stored_column::optional_text_column;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::{Instant, timeout_at};

use crate::account::errors::ProviderAccountRegistryError;
use crate::account::observer::{
    ClosedWindow, ObserverShared, ProviderAccountObserver, ProviderAccountObserverError,
    READ_BOUND, ladder, log_read_failure, signed_out_token,
};
use crate::account::registry::{HealthObserver, RegisteredAccount, refusal_or_failure};
use crate::account::usage_turns::unpriced::UnpricedUsageKey;
use crate::account::usage_turns::{
    credential_generation_binding, mint_sessionless_turn_id, sessionless_usage_turn_statement,
};
use crate::driver::contract::account::{
    ProviderWindowTurnLegs, WindowTurnAnswer, WindowTurnReceipt,
};
use crate::driver::contract::error::DriverError;
use crate::driver::ports::HeldRequest;

pub(super) mod schedule;

/// A scheduled reset requires both switches. A token read follows the same consent
/// as other limits reads, including the person's deliberate request.
#[derive(Clone)]
pub(super) enum TurnPurpose {
    /// A window reset, including one started by a pasted token's limits read.
    Window,
    /// A limits read on the account's cadence or a deliberate check.
    Limits(HealthObserver, Option<Weak<()>>),
}

impl TurnPurpose {
    /// Preserve the writer that asked for this observation through settlement.
    pub(super) fn writer(&self) -> HealthObserver {
        match self {
            Self::Window => HealthObserver::Background,
            Self::Limits(writer, _) => *writer,
        }
    }

    // The live file can also change through repair. Check it at the native handoff even
    // when no explicit settings write has withdrawn the dispatch identity.
    fn is_current(&self, settings: &MachineSettings) -> bool {
        match self {
            Self::Window => super::windows_enabled(settings),
            Self::Limits(writer, interval) => {
                (*writer == HealthObserver::Probe || settings.keep_accounts_fresh)
                    && interval
                        .as_ref()
                        .is_none_or(|claim| claim.strong_count() != 0)
            }
        }
    }
}

const WINDOW_START_JOB: &str = "provider account window start";

// A detached turn may take 30 seconds to acknowledge its interrupt. Leave time
// for the driver to collect the final buffered usage before releasing the home.
const WINDOW_TURN_SETTLEMENT: Duration = Duration::from_secs(35);

const SELECT_WINDOW_RESETS_SQL: &str = "SELECT COALESCE(windows.resets_at, windows.last_reset_at)
       FROM provider_account_usage_windows AS windows
       JOIN provider_accounts AS accounts USING (account_id)
      WHERE account_id = ?
        AND windows.observed_credential_generation = accounts.credential_generation";

const SELECT_WINDOW_START_SENT_SQL: &str = "
  SELECT window_start_sent_at
    FROM provider_accounts
   WHERE account_id = ? AND removal_intent = 0";

static RECORD_WINDOW_START_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET window_start_sent_at = CASE WHEN credential_generation = @generation THEN @sent_at
                                      ELSE window_start_sent_at END,
         updated_at = {DATABASE_NOW_SQL}
   WHERE account_id = @account_id AND removal_intent = 0"
    )
});

// An account's stored windows' resets, `None` where none is stored, and its last window-start
// turn.
struct AccountWindows {
    resets: Vec<Option<jiff::Timestamp>>,
    last_sent: Option<jiff::Timestamp>,
}

impl AccountWindows {
    async fn read(
        reads: &DatabaseReadPool,
        account_id: ProviderAccountId,
    ) -> Result<Self, ProviderAccountRegistryError> {
        reads
            .read(ReadLength::Short, move |connection| {
                let last_sent = connection
                    .prepare_cached(SELECT_WINDOW_START_SENT_SQL)?
                    .query_row([account_id.as_str()], |row| {
                        optional_text_column(row, 0, WireInstant::try_from)
                    })
                    .optional()?
                    .ok_or(ProviderAccountRegistryError::NotFound)?;
                let resets = connection
                    .prepare_cached(SELECT_WINDOW_RESETS_SQL)?
                    .query_map([account_id.as_str()], |row| {
                        optional_text_column(row, 0, WireInstant::try_from)
                    })?
                    .map(|reset| Ok(reset?.and_then(|reset| reset.timestamp())))
                    .collect::<Result<_, rusqlite::Error>>()?;
                Ok(Self {
                    resets,
                    last_sent: last_sent.and_then(|sent| sent.timestamp()),
                })
            })
            .await
    }

    // Whether a window is closed at `now` and no window-start turn started it.
    fn has_unstarted_closed_window(&self, now: jiff::Timestamp) -> bool {
        self.resets
            .iter()
            .any(|reset| match (*reset, self.last_sent) {
                (Some(reset), _) if reset > now => false,
                (Some(reset), Some(sent)) => sent < reset,
                (None, Some(_)) => false,
                (_, None) => true,
            })
    }

    fn upcoming(&self, now: jiff::Timestamp) -> impl Iterator<Item = SystemTime> {
        self.resets
            .iter()
            .flatten()
            .filter(move |reset| **reset > now)
            .map(|reset| SystemTime::from(*reset))
    }
}

impl ProviderAccountObserver {
    /// Wait out any booking already in progress and cancel all outstanding wakes before
    /// uninstalling the helper. Return false if a wake still needs the helper or if
    /// the uninstaller cannot take over an outstanding cancellation.
    pub async fn release_wakes(&self) -> bool {
        self.shared
            .windows
            .release_wakes(self.shared.wall_clock.as_ref())
            .await
    }
}

impl ObserverShared {
    /// Check the account after a reset or sign-in.
    pub(super) fn spawn_window_start(self: Arc<Self>, provider_account_id: ProviderAccountId) {
        tokio::spawn(async move {
            if let Err(error) = self.start_windows(provider_account_id).await {
                log_read_failure(&error);
            }
        });
    }

    /// Drain only changed wake times, without holding up any provider read or turn.
    pub(super) fn spawn_wake_update(self: Arc<Self>) {
        if !self.windows.begin_update() {
            return;
        }
        tokio::spawn(async move {
            self.windows.apply_pending(self.wall_clock.as_ref()).await;
        });
    }

    /// Restore the current accounts after wake before asking any of them to start a window.
    fn spawn_every_window_start(self: Arc<Self>) {
        tokio::spawn(async move {
            let _publication = self.registry.publication().await;
            if super::windows_enabled(&self.settings.borrow()) {
                match self.registry.list(None).await {
                    Ok(accounts) => self.arm_accounts(&accounts).await,
                    Err(error) => log_read_failure(&ProviderAccountObserverError::Registry(error)),
                }
            }
        });
    }

    /// Watch wakes and the settings file, including repairs from an ordinary read.
    /// Neither path may prompt for a helper installation or removal.
    pub(super) fn spawn_wake_watch(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let mut wakes = self.scheduler.on_wake();
        let mut settings = self.settings.clone();
        let this = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut following = true;
            loop {
                tokio::select! {
                    changed = settings.changed(), if following => {
                        if changed.is_err() {
                            following = false;
                            continue;
                        }
                        let Some(shared) = this.upgrade() else { return };
                        let observer = ProviderAccountObserver { shared };
                        let _publication = observer.shared.registry.publication().await;
                        if let Err(error) = observer.sync_maintenance(None).await {
                            log_read_failure(&error);
                            if matches!(error, ProviderAccountObserverError::Registry(_))
                                && let Err(error) = observer.shared.schedule
                                    .recover_maintenance(this.clone())
                            {
                                log_read_failure(&error.into());
                            }
                        }
                    }
                    wake = wakes.recv() => match wake {
                        Ok(_) | Err(RecvError::Lagged(_)) => match this.upgrade() {
                            Some(shared) => shared.spawn_every_window_start(),
                            None => return,
                        },
                        Err(RecvError::Closed) => return,
                    }
                }
            }
        })
    }

    /// Start one turn for closed windows. Fails on a read, schedule, or usage write error.
    pub(super) async fn start_windows(
        self: &Arc<Self>,
        provider_account_id: ProviderAccountId,
    ) -> Result<(), ProviderAccountObserverError> {
        let Some(turn) = self.refresh_windows(&provider_account_id).await? else {
            return Ok(());
        };
        self.start_closed_windows(turn).await
    }

    pub(super) fn spawn_closed_windows(
        self: Arc<Self>,
        closed: impl ExactSizeIterator<Item = ClosedWindow> + Send + 'static,
    ) {
        if closed.len() > 0 {
            tokio::spawn(async move {
                for turn in closed {
                    if let Err(error) = self.start_closed_windows(turn).await {
                        log_read_failure(&error);
                    }
                }
            });
        }
    }

    async fn start_closed_windows(
        self: &Arc<Self>,
        (account, legs): ClosedWindow,
    ) -> Result<(), ProviderAccountObserverError> {
        let shared = Arc::clone(self);
        let answer = self
            .window_starts
            .run_if_free(account.account_id.clone(), move || {
                async move {
                    shared
                        .send_window_turn(account, legs)
                        .await
                        .map_err(Arc::new)
                }
                .boxed()
            })
            .await?;
        match answer {
            None | Some(Ok(())) => Ok(()),
            Some(Err(error)) => Err(ProviderAccountObserverError::WindowStartFailed(error)),
        }
    }

    // Read and arm under the same hold as switch changes and removal. Only a closed window
    // needs a turn. Neither the turn nor helper I/O runs under the publication hold.
    pub(super) async fn refresh_windows(
        self: &Arc<Self>,
        id: &ProviderAccountId,
    ) -> Result<Option<ClosedWindow>, ProviderAccountObserverError> {
        let turn = async {
            let _publication = self.registry.publication().await;
            let account = match self.registry.read(id.clone()).await {
                Ok(account) => account,
                Err(ProviderAccountRegistryError::NotFound) => {
                    self.windows.forget(id);
                    return Ok(None);
                }
                Err(error) => return Err(error.into()),
            };
            self.arm_windows(&account).await
        }
        .await;
        Arc::clone(self).spawn_wake_update();
        turn
    }

    // Startup and later looks select the same timers under account publication.
    pub(super) async fn arm_windows(
        &self,
        account: &RegisteredAccount,
    ) -> Result<Option<ClosedWindow>, ProviderAccountObserverError> {
        let id = &account.account_id;
        let Some(legs) = self
            .window_turn_legs
            .get(&account.provider)
            .filter(|_| self.can_start_windows(account))
        else {
            self.windows.forget(id);
            return Ok(None);
        };
        let windows = AccountWindows::read(&self.database_reads, id.clone()).await?;
        let hold = self.registry.read_hold(id.clone()).await?;
        let now = ladder::timestamp(self.wall_clock.now());
        self.windows.arm(
            id,
            self.settings.borrow().wake_for_window_start,
            &hold,
            windows.upcoming(now),
        )?;
        Ok(windows
            .has_unstarted_closed_window(now)
            .then(|| (account.clone(), Arc::clone(legs))))
    }

    /// Whether the machine's switches and this login permit window starts.
    pub(super) fn can_start_windows(&self, account: &RegisteredAccount) -> bool {
        let settings = self.settings.borrow();
        super::windows_enabled(&settings)
            && account
                .health
                .as_ref()
                .is_some_and(|health| health.state == ProviderAccountHealthState::Authenticated)
    }

    /// Check the account after waiting on the provider queue and at final admission.
    pub(super) fn can_read_account(
        &self,
        account: &RegisteredAccount,
        writer: HealthObserver,
    ) -> bool {
        (writer == HealthObserver::Probe || self.settings.borrow().keep_accounts_fresh)
            && self.windows.is_running()
            && self.account_is_idle(&account.account_id)
    }

    fn account_is_idle(&self, id: &ProviderAccountId) -> bool {
        !self.accounts_in_flight.is_in_flight(id)
            && self.live_turns.sessions_with_live_turns(id).is_empty()
    }

    /// Preserve the payer selected before entering the home and provider queues.
    pub(super) fn same_payer(payer: &RegisteredAccount, account: &RegisteredAccount) -> bool {
        account.account_id == payer.account_id
            && account.provider == payer.provider
            && account.credential_generation == payer.credential_generation
            && account.credential_home == payer.credential_home
            && account.observed_auth_mode == payer.observed_auth_mode
    }

    // The home and provider reader already belong to this read. Take only publication,
    // so the dispatch decision is ordered with the latest opt-out and no driver work
    // happens inside the hold.
    async fn admit_turn(
        &self,
        payer: &RegisteredAccount,
        purpose: TurnPurpose,
    ) -> Result<Option<Weak<()>>, ProviderAccountRegistryError> {
        let _publication = self.registry.publication().await;
        let account = match self.registry.read(payer.account_id.clone()).await {
            Ok(account) => account,
            Err(ProviderAccountRegistryError::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        if !Self::same_payer(payer, &account) || !purpose.is_current(&self.settings.borrow()) {
            return Ok(None);
        }
        match purpose {
            TurnPurpose::Window => {
                if !self.can_start_windows(&account) {
                    return Ok(None);
                }
                let windows =
                    AccountWindows::read(&self.database_reads, account.account_id.clone()).await?;
                if !windows.has_unstarted_closed_window(ladder::timestamp(self.wall_clock.now())) {
                    return Ok(None);
                }
            }
            TurnPurpose::Limits(..) => {
                if signed_out_token(&account).is_some() {
                    return Ok(None);
                }
            }
        }
        if !self.can_read_account(&account, purpose.writer()) {
            return Ok(None);
        }
        Ok(self.windows.admit(&account.account_id, purpose))
    }

    // Under the home's hold: the windows read again, since a turn that ended since the look may
    // have started them, and one turn spent where a closed window is still not started.
    async fn send_window_turn(
        self: &Arc<Self>,
        payer: RegisteredAccount,
        legs: Arc<dyn ProviderWindowTurnLegs>,
    ) -> Result<(), ProviderAccountObserverError> {
        let one_at_a_time = self.one_reader_at_a_time.get(&payer.provider).cloned();
        let _reader_turn = match &one_at_a_time {
            Some(one_at_a_time) => Some(one_at_a_time.lock().await),
            None => None,
        };
        // A switch, sign-in or regular turn may have arrived while waiting for the reader.
        let account = self.registry.read(payer.account_id.clone()).await?;
        if !Self::same_payer(&payer, &account)
            || !self.can_start_windows(&account)
            || !self.can_read_account(&account, HealthObserver::Background)
        {
            return Ok(());
        }
        let windows = AccountWindows::read(&self.database_reads, payer.account_id).await?;
        if !windows.has_unstarted_closed_window(ladder::timestamp(self.wall_clock.now()))
            || ladder::hold_in_force(&self.registry, &account.account_id, self.wall_clock.now())
                .await?
                .is_some()
        {
            return Ok(());
        }
        let folders = self
            .account_reader
            .resolve_account_folders(account.account_id.clone())
            .await
            .map_err(ProviderAccountObserverError::Folders)?;
        if let Some(token_legs) = self.token_limits_legs_of(&account) {
            if self
                .read_token_limits(&account, token_legs, folders, TurnPurpose::Window)
                .await?
                .is_none()
            {
                return Ok(());
            }
            self.schedule.restart(&account.account_id)?;
            return self.refresh_windows(&account.account_id).await.map(drop);
        }
        let answer = self
            .read_window_turn(&account, TurnPurpose::Window, |receipt| {
                legs.start_window(
                    account.account_id.clone(),
                    folders,
                    account.observed_auth_mode,
                    receipt,
                )
            })
            .await?;
        if let ControlFlow::Continue((_, receipt)) = answer {
            self.record_window_turn(&account, &receipt).await?;
        }
        Ok(())
    }

    /// Keep the payer through cancellation of a dispatched turn. Only the receipt
    /// can outlive the read deadline. Break if the turn lost consent before launch.
    /// Fails if admission cannot be checked. Settle the receipt even without an answer.
    pub(super) async fn read_window_turn<T, F>(
        self: &Arc<Self>,
        account: &RegisteredAccount,
        purpose: TurnPurpose,
        start: impl FnOnce(WindowTurnReceipt) -> F,
    ) -> Result<ControlFlow<(), (Option<T>, WindowTurnReceipt)>, ProviderAccountObserverError>
    where
        F: Future<Output = Result<T, DriverError>>,
    {
        let deadline = Instant::now() + READ_BOUND;
        let Some(claim) = self.admit_turn(account, purpose.clone()).await? else {
            return Ok(ControlFlow::Break(()));
        };
        let shared = Arc::downgrade(self);
        let id = account.account_id.clone();
        let receipt = WindowTurnReceipt::until(deadline, move || {
            let observer = shared.upgrade()?;
            (observer.account_is_idle(&id)
                && purpose.is_current(&observer.settings.borrow())
                && claim.strong_count() != 0)
                .then(|| observer.wall_clock.now())
        });
        let answer = {
            let mut read = std::pin::pin!(start(receipt.clone()));
            match timeout_at(deadline, &mut read).await {
                Ok(Ok(answer)) => (Instant::now() < deadline).then_some(answer),
                Ok(Err(_)) if receipt.was_withdrawn() => None,
                Ok(Err(error)) => {
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "an account's window-start turn failed"
                    );
                    None
                }
                Err(_elapsed) => {
                    tracing::warn!("an account's window-start turn took too long");
                    if receipt.sent_at().is_some()
                        && receipt.answer().is_none()
                        && timeout_at(deadline + WINDOW_TURN_SETTLEMENT, read)
                            .await
                            .is_err()
                    {
                        tracing::warn!("a window-start turn did not settle after its deadline");
                    }
                    None
                }
            }
        };
        if receipt.answer().is_none()
            && (receipt.was_withdrawn() || (receipt.sent_at().is_none() && receipt.is_withdrawn()))
        {
            return Ok(ControlFlow::Break(()));
        }
        Ok(ControlFlow::Continue((answer, receipt)))
    }

    /// Writes a confirmed turn even when the rest of the read failed or expired. One write
    /// stores each request's held usage row and the turn's time on the original account.
    /// Fails with [`ProviderAccountRegistryError::NotFound`] for an unregistered account.
    /// A failed hand-off to repricing leaves its held row for the next start.
    pub(super) async fn record_window_turn(
        &self,
        account: &RegisteredAccount,
        receipt: &WindowTurnReceipt,
    ) -> Result<(), ProviderAccountObserverError> {
        let spends = match receipt.answer() {
            Some(WindowTurnAnswer::Spent(spends)) => spends,
            Some(WindowTurnAnswer::Refused) => {
                tracing::warn!("the provider refused an account's window-start turn");
                return Ok(());
            }
            None => return Ok(()),
        };
        let provider_account_id = &account.account_id;
        let sent_at = ladder::wire_instant(
            receipt
                .sent_at()
                .expect("the driver started the confirmed turn"),
        );
        let mut statements: Vec<WriteStatement> = spends
            .iter()
            .map(|spend| {
                sessionless_usage_turn_statement(
                    &mint_sessionless_turn_id(),
                    provider_account_id,
                    Some(account.credential_generation),
                    &sent_at,
                    &self.daemon_started_at,
                    spend,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
            })
            .collect();
        statements.push(WriteStatement {
            sql: std::borrow::Cow::Borrowed(RECORD_WINDOW_START_SQL.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@account_id", provider_account_id.as_str()),
                credential_generation_binding("@generation", account.credential_generation),
                text_binding("@sent_at", sent_at.as_str()),
            ]),
            expected_row_count: Some(1),
        });
        self.database_writer
            .write(statements)
            .await
            .map_err(refusal_or_failure)?;
        let Some(repricing) = self.request_held.port() else {
            return Ok(());
        };
        for spend in spends {
            let held = HeldRequest {
                key: UnpricedUsageKey {
                    provider: account.provider.clone(),
                    account_id: provider_account_id.clone(),
                    model_id: spend.model_id.clone(),
                    speed: spend.speed.clone(),
                    processing_region: None,
                },
                // Written held, so the hand-off has no row to mark.
                row_ids: Vec::new(),
            };
            if let Err(error) = repricing.request_held(held).await {
                tracing::warn!(
                    error = &*error as &(dyn std::error::Error + 'static),
                    "a window-start turn's request was not handed over for pricing; it waits for \
                     the next start"
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use rstest::rstest;
    use rusqlite::types::Value;
    use sidekicks_contracts::provider::id::ProviderId;
    use sidekicks_contracts::wire::instant::WireInstant;
    use sidekicks_platforms::WallClock as _;
    use sidekicks_store::database::statement::{
        StatementBindings, WriteStatement, nullable_text_binding, text_binding,
    };
    use sidekicks_store::database::writer::test_file::TestDatabase;

    use super::WINDOW_START_JOB;
    use crate::account::observer::ladder::wire_instant;
    use crate::account::observer::test_fixture::{
        Fixture, ScriptedLegs, TestClock, new_clock, usage_rows,
    };
    use crate::account::registry::RegisteredAccount;
    use crate::account::wake_helper::WakeHelperCall;
    use crate::driver::schema::schema_parts;
    use crate::driver::test_registry::{first_provider, second_provider};

    const FIVE_HOURS: i64 = 300;
    const WEEK: i64 = 10_080;

    // Where a stored window's reset lies against the clock.
    #[derive(Clone, Copy, Debug)]
    enum Reset {
        Passed,
        Absent,
        Ahead(Duration),
    }

    async fn open(database: &TestDatabase, data_folder: &Path, clock: Arc<TestClock>) -> Fixture {
        Fixture::open(database, data_folder, clock, ScriptedLegs::default()).await
    }

    // Stores `account`'s `window_mins` window, its reset at `reset` or none, read now.
    async fn store_window(
        fixture: &Fixture,
        account: &RegisteredAccount,
        window_mins: i64,
        reset: Option<SystemTime>,
    ) {
        fixture
            .writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "INSERT INTO provider_account_usage_windows
                       (account_id, limit_id, window_mins, used_percent, resets_at, observed_at,
                        observed_credential_generation, source)
                     VALUES (@account_id, 'default', @window_mins, 0, @resets_at, @observed_at, 1,
                             'probe')
                     ON CONFLICT (account_id, limit_id, IFNULL(window_mins, label))
                     DO UPDATE SET resets_at = excluded.resets_at,
                                   observed_at = excluded.observed_at",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@account_id", account.account_id.as_str()),
                    (Cow::Borrowed("@window_mins"), Value::Integer(window_mins)),
                    nullable_text_binding(
                        "@resets_at",
                        reset.map(wire_instant).as_ref().map(WireInstant::as_str),
                    ),
                    text_binding("@observed_at", wire_instant(fixture.clock.now()).as_str()),
                ]),
                expected_row_count: Some(1),
            }])
            .await
            .expect("the window is stored");
    }

    async fn look(fixture: &Fixture, account: &RegisteredAccount) {
        fixture
            .observer
            .shared
            .start_windows(account.account_id.clone())
            .await
            .expect("the windows are looked at");
        fixture.observer.shared.windows.wait_idle().await;
    }

    fn window_starts(fixture: &Fixture, provider: &ProviderId) -> usize {
        fixture.turns[provider].window_starts()
    }

    // Every closed window, of either length on either provider, takes one turn, written as one
    // usage row with no session, handed to the repricing, and a second look spends none; a running
    // window takes none and arms the timer for its reset. Killed by a running window read as closed
    // (a turn on the running cases), by a weekly window skipped (none on the weekly cases), by a
    // turn sent again for one reset (two), and by a row never handed over.
    #[rstest]
    #[case::a_passed_weekly_reset_on_the_first_provider(first_provider(), WEEK, Reset::Passed, 1)]
    #[case::no_stored_reset_on_the_second_provider(second_provider(), FIVE_HOURS, Reset::Absent, 1)]
    #[case::a_reset_within_five_hours_reads_as_started(
        second_provider(),
        FIVE_HOURS,
        Reset::Ahead(Duration::from_mins(299)),
        0
    )]
    #[case::a_running_weekly_window_is_not_closed(
        first_provider(),
        WEEK,
        Reset::Ahead(Duration::from_hours(80)),
        0
    )]
    #[tokio::test(start_paused = true)]
    async fn each_closed_window_takes_one_turn_on_each_provider(
        #[case] provider: ProviderId,
        #[case] window_mins: i64,
        #[case] reset: Reset,
        #[case] turns: usize,
    ) {
        let database = TestDatabase::new(schema_parts());
        let data_folder = tempfile::tempdir().expect("a data folder");
        let fixture = open(&database, data_folder.path(), new_clock()).await;
        let account = fixture.register_on(provider.clone(), None).await;
        let now = fixture.clock.now();
        let reset_at = match reset {
            Reset::Passed => Some(now - Duration::from_mins(1)),
            Reset::Absent => None,
            Reset::Ahead(by) => Some(now + by),
        };
        store_window(&fixture, &account, window_mins, reset_at).await;

        look(&fixture, &account).await;
        look(&fixture, &account).await;

        assert_eq!(window_starts(&fixture, &provider), turns);
        let other = if provider == first_provider() {
            second_provider()
        } else {
            first_provider()
        };
        assert_eq!(window_starts(&fixture, &other), 0);
        assert_eq!(
            usage_rows(&database, &account),
            vec![(None::<String>, 1_i64); turns]
        );
        assert_eq!(
            fixture.held_requests.handed_over(),
            vec![(provider.clone(), account.account_id.clone()); turns]
        );
        assert_eq!(
            fixture
                .scheduler
                .waiting_job_names()
                .contains(&WINDOW_START_JOB),
            matches!(reset, Reset::Ahead(_))
        );
    }

    // A restarted observer spends no second turn on the reset the first one started, and spends
    // one again once the window that turn started has reset in turn. Killed by the turn's time
    // kept in memory (a second turn after the restart) and by a stored time blocking every later
    // reset (no turn after the next one).
    #[tokio::test(start_paused = true)]
    async fn a_restart_after_the_fire_fires_nothing_until_the_next_reset() {
        let database = TestDatabase::new(schema_parts());
        let data_folder = tempfile::tempdir().expect("a data folder");
        let clock = new_clock();
        let before = open(&database, data_folder.path(), Arc::clone(&clock)).await;
        let account = before.register().await;
        store_window(
            &before,
            &account,
            FIVE_HOURS,
            Some(clock.now() - Duration::from_mins(1)),
        )
        .await;
        look(&before, &account).await;
        assert_eq!(window_starts(&before, &first_provider()), 1);
        drop(before);

        let after = open(&database, data_folder.path(), Arc::clone(&clock)).await;
        look(&after, &account).await;
        assert_eq!(window_starts(&after, &first_provider()), 0);

        store_window(
            &after,
            &account,
            FIVE_HOURS,
            Some(clock.now() + Duration::from_hours(5)),
        )
        .await;
        clock.advance(Duration::from_hours(6));
        look(&after, &account).await;
        assert_eq!(window_starts(&after, &first_provider()), 1);
        assert_eq!(usage_rows(&database, &account).len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_switch_off_fires_nothing() {
        let database = TestDatabase::new(schema_parts());
        let data_folder = tempfile::tempdir().expect("a data folder");
        let fixture = open(&database, data_folder.path(), new_clock()).await;
        let account = fixture.register().await;
        store_window(
            &fixture,
            &account,
            WEEK,
            Some(fixture.clock.now() - Duration::from_mins(1)),
        )
        .await;

        for (fresh, start) in [(true, false), (false, true)] {
            fixture.settings.send_modify(|settings| {
                settings.keep_accounts_fresh = fresh;
                settings.start_usage_windows_automatically = start;
            });
            look(&fixture, &account).await;
            assert_eq!(window_starts(&fixture, &first_provider()), 0);
            assert_eq!(
                usage_rows(&database, &account),
                [] as [(Option<String>, i64); 0]
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_reset_ahead_books_a_wake_only_with_the_wake_switch_on() {
        let database = TestDatabase::new(schema_parts());
        let data_folder = tempfile::tempdir().expect("a data folder");
        let fixture = open(&database, data_folder.path(), new_clock()).await;
        let account = fixture.register().await;
        let reset = fixture.clock.now() + Duration::from_hours(2);
        store_window(&fixture, &account, FIVE_HOURS, Some(reset)).await;
        let stored_reset = SystemTime::from(
            wire_instant(reset)
                .timestamp()
                .expect("a stored reset reads as an instant"),
        );

        look(&fixture, &account).await;
        assert_eq!(fixture.wakes.calls(), [] as [WakeHelperCall; 0]);

        fixture
            .settings
            .send_modify(|settings| settings.wake_for_window_start = true);
        look(&fixture, &account).await;
        assert_eq!(fixture.wakes.calls(), [WakeHelperCall::Book(stored_reset)]);

        fixture
            .settings
            .send_modify(|settings| settings.wake_for_window_start = false);
        look(&fixture, &account).await;
        assert_eq!(
            fixture.wakes.calls(),
            [
                WakeHelperCall::Book(stored_reset),
                WakeHelperCall::Cancel(stored_reset),
            ]
        );
        assert_eq!(window_starts(&fixture, &first_provider()), 0);
    }
}
