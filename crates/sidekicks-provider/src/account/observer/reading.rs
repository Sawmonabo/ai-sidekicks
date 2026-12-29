//! Limits reads share one home flight and recheck the original payer after all queue waits.

use std::ops::ControlFlow;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use futures::FutureExt as _;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountId, ProviderAccountNotification,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_std::mutex_lock::lock;

use super::schedule::{FirstRead, OBSERVATION_INTERVAL};
use super::window_start::TurnPurpose;
use super::{
    AccountReadAnswer, AccountReading, ObserverShared, ProviderAccountObserverError, READ_BOUND,
    ReadAsker, ladder, log_read_failure, signed_out_token,
};
use crate::account::credential_home::{
    CredentialHome, CredentialHomeCondition, classify_credential_home,
};
use crate::account::registry::{HealthObserver, RegisteredAccount};
use crate::driver::contract::account::{ProviderObservation, ProviderObserveLegs};
use crate::driver::{AccountFoldersError, ProviderAccountFolders};

// How old the last read may be for `Check now` to answer it rather than read again.
const CHECK_NOW_FLOOR: Duration = Duration::from_mins(1);

// A hold or recent reading answers the request immediately. Otherwise keep
// the last reading to report if the home or dispatch is no longer available.
type ReadGate = ControlFlow<AccountReadAnswer, Option<AccountReading>>;

impl super::ProviderAccountObserver {
    /// A read of this login in this daemon failed at or after the saved observation.
    /// Keep the old figure for display, but do not use it to move work to another login.
    pub fn superseded(
        &self,
        account: &ProviderAccountId,
        generation: CredentialGeneration,
        at: &WireInstant,
    ) -> bool {
        lock(&self.shared.accounts)
            .get(account)
            .and_then(|memory| memory.failed_at.as_ref())
            .is_some_and(|(login, failed)| {
                *login == generation && failed.timestamp() >= at.timestamp()
            })
    }

    /// Resolve a usage action under the caller's account hold. The driver
    /// enforces backoff for the usage request itself, including a follow-up
    /// after redeeming a credit. Fails if the account or home is unavailable.
    pub async fn usage_action_folders(
        &self,
        id: &ProviderAccountId,
    ) -> Result<ProviderAccountFolders, ProviderAccountObserverError> {
        self.shared
            .account_reader
            .resolve_account_folders(id.clone())
            .await
            .map_err(ProviderAccountObserverError::Folders)
    }
}

impl ObserverShared {
    /// Keep failed readings separate from the cached reply used by manual checks.
    pub(super) fn remember(
        &self,
        account_id: &ProviderAccountId,
        generation: CredentialGeneration,
        reading: &AccountReading,
        unanswered_in_a_row: u32,
        recorded: bool,
    ) {
        let mut accounts = lock(&self.accounts);
        let memory = accounts.entry(account_id.clone()).or_default();
        // A later partial reading can refresh some windows while leaving others stale.
        if !recorded || !matches!(reading.observation, Some(ProviderObservation::Figures(_))) {
            memory.failed_at = Some((generation, reading.read_at.clone()));
        }
        if recorded {
            memory.generation = Some(generation);
            memory.last = Some(reading.clone());
            memory.unanswered_in_a_row = unanswered_in_a_row;
        }
    }

    /// A count can arrive without windows. Publish that change without treating
    /// an otherwise unanswered read as a login or usage recovery.
    pub(super) async fn publish_reset_count(
        &self,
        previous: &RegisteredAccount,
    ) -> Result<(), ProviderAccountObserverError> {
        let publication = self.registry.publication().await;
        let current = publication.read(previous.account_id.clone()).await?;
        if previous.same_payer_as(&current)
            && current.reset_credits_available != previous.reset_credits_available
        {
            self.publisher
                .publish(ProviderAccountNotification::AccountChanged {
                    account: current.to_provider_account(),
                });
        }
        Ok(())
    }

    /// Start a due read tied to the job's current interval.
    pub(super) fn spawn_read(
        self: Arc<Self>,
        provider_account_id: ProviderAccountId,
        interval: Weak<()>,
        asker: ReadAsker,
    ) {
        tokio::spawn(async move {
            // Publication schedules the job while sign-in still owns this account. Its
            // in-flight guard is the last hold released, after the home and renewal barrier.
            // A competing operation can retain the account, so bound this wait too.
            if matches!(asker, ReadAsker::SignIn(_)) {
                let released = self.accounts_in_flight.take_when_free(|| {
                    (!self.accounts_in_flight.is_in_flight(&provider_account_id)).then_some(())
                });
                if tokio::time::timeout(READ_BOUND, released).await.is_err() {
                    return;
                }
            }
            if let Err(error) = self.read(provider_account_id, asker, Some(interval)).await {
                log_read_failure(&error);
            }
        });
    }

    // Apply the same floor and hold before joining a read and after taking the home.
    // An account switch can refresh a login, but only Check now or a scheduled read
    // can spend a turn to read limits.
    async fn read_gate(
        &self,
        account: &RegisteredAccount,
        asker: ReadAsker,
        interval: Option<&Weak<()>>,
    ) -> Result<ReadGate, ProviderAccountObserverError> {
        let provider_account_id = &account.account_id;
        let last = lock(&self.accounts)
            .get(provider_account_id)
            .filter(|memory| memory.generation == Some(account.credential_generation))
            .and_then(|memory| memory.last.clone());
        if interval.is_some_and(|interval| interval.strong_count() == 0)
            || matches!(asker, ReadAsker::SignIn(login)
                if FirstRead::for_registration(account) != FirstRead::SignIn(login))
            || (asker.writer() == HealthObserver::Background
                && !self.settings.borrow().keep_accounts_fresh)
            || (!matches!(
                asker,
                ReadAsker::CheckNow | ReadAsker::FirstCadence | ReadAsker::Cadence
            ) && self.token_limits_legs_of(account).is_some())
        {
            return Ok(ControlFlow::Break(AccountReadAnswer::NotNow { last }));
        }
        let now = self.wall_clock.now();
        if let Some(until) = ladder::hold_in_force(&self.registry, provider_account_id, now).await?
        {
            return Ok(ControlFlow::Break(AccountReadAnswer::Held { until }));
        }
        // A paid interval is checked under the home hold, so callers still join
        // an in-flight read and a restarted timer waits out only its remainder.
        let floor = match asker {
            ReadAsker::FirstCadence if self.token_limits_legs_of(account).is_some() => None,
            ReadAsker::FirstCadence | ReadAsker::SignIn(_) => Some(OBSERVATION_INTERVAL),
            ReadAsker::CheckNow | ReadAsker::Switch => Some(CHECK_NOW_FLOOR),
            ReadAsker::Cadence | ReadAsker::TurnEnd | ReadAsker::Dictation => None,
        };
        if let (Some(floor), Some(last)) = (floor, &last)
            && remaining_floor(now, &last.read_at, floor).is_some()
        {
            return Ok(ControlFlow::Break(AccountReadAnswer::Read(last.clone())));
        }
        if !self.can_read_account(account, asker.writer()) {
            return Ok(ControlFlow::Break(AccountReadAnswer::NotNow { last }));
        }
        Ok(ControlFlow::Continue(last))
    }

    /// Join the account's current read or start one under the home's hold.
    /// Fails if the account, provider, home flight or observation is unavailable.
    pub(super) async fn read(
        self: &Arc<Self>,
        provider_account_id: ProviderAccountId,
        asker: ReadAsker,
        interval: Option<Weak<()>>,
    ) -> Result<AccountReadAnswer, ProviderAccountObserverError> {
        let account = self.registry.read(provider_account_id.clone()).await?;
        let last = match self.read_gate(&account, asker, interval.as_ref()).await? {
            ControlFlow::Break(answer) => return Ok(answer),
            ControlFlow::Continue(last) => last,
        };
        let legs = self
            .legs
            .get(&account.provider)
            .cloned()
            .ok_or(ProviderAccountObserverError::ProviderUnobserved)?;
        let shared = Arc::clone(self);
        let answer = self
            .reads
            .run_if_free(provider_account_id.clone(), move || {
                async move {
                    let generation = account.credential_generation;
                    let answer = shared
                        .take_reading(account, legs, asker, interval)
                        .await
                        .inspect_err(|_| {
                            // Home, transport or storage errors can abort before a reading is recorded.
                            let failed = ladder::wire_instant(shared.wall_clock.now());
                            lock(&shared.accounts)
                                .entry(provider_account_id.clone())
                                .or_default()
                                .failed_at = Some((generation, failed));
                        })
                        .map_err(Arc::new)?;
                    // The home's task can outlive all its askers. Reconcile the committed
                    // windows here, after the provider queue is released. A scheduled turn
                    // can start only after the task has also released the home.
                    match answer {
                        ControlFlow::Break(answer) => Ok((answer, None)),
                        ControlFlow::Continue(reading) => {
                            let closed = match shared.refresh_windows(&provider_account_id).await {
                                Ok(closed) => closed,
                                Err(error) => {
                                    log_read_failure(&error);
                                    None
                                }
                            };
                            Ok((AccountReadAnswer::Read(reading), closed))
                        }
                    }
                }
                .boxed()
            })
            .await?;
        match answer {
            None => Ok(AccountReadAnswer::NotNow { last }),
            Some(Ok((answer, closed))) => {
                Arc::clone(self).spawn_closed_windows(closed.into_iter());
                Ok(answer)
            }
            Some(Err(error)) => Err(ProviderAccountObserverError::ReadFailed(error)),
        }
    }

    // The read itself, run under the home's hold: the provider's one reader at a time where its
    // reads each start a process, the answer bounded, then stored.
    async fn take_reading(
        self: &Arc<Self>,
        payer: RegisteredAccount,
        legs: Arc<dyn ProviderObserveLegs>,
        asker: ReadAsker,
        interval: Option<Weak<()>>,
    ) -> Result<ControlFlow<AccountReadAnswer, AccountReading>, ProviderAccountObserverError> {
        let one_at_a_time = self.one_reader_at_a_time.get(&payer.provider).cloned();
        let _reader_turn = match &one_at_a_time {
            Some(one_at_a_time) => Some(one_at_a_time.lock().await),
            None => None,
        };
        // The provider queue may have kept this home waiting while settings changed.
        let account = self.registry.read(payer.account_id.clone()).await?;
        if !payer.same_payer_as(&account) {
            return Ok(ControlFlow::Break(AccountReadAnswer::NotNow { last: None }));
        }
        // Other usage reads share the hold but never queue work on a model request.
        let Ok(_usage) = self.usage_reads.try_acquire(account.account_id.clone()) else {
            return Ok(ControlFlow::Break(AccountReadAnswer::NotNow { last: None }));
        };
        let last = match self.read_gate(&account, asker, interval.as_ref()).await? {
            ControlFlow::Break(answer) => return Ok(ControlFlow::Break(answer)),
            ControlFlow::Continue(last) => last,
        };
        let writer = asker.writer();
        if let Some(health) = signed_out_token(&account) {
            return Ok(ControlFlow::Continue(AccountReading {
                observation: Some(ProviderObservation::OutOfScope),
                read_at: health.observed_at.clone(),
            }));
        }
        let token_limits = self.token_limits_legs_of(&account);
        if token_limits.is_some()
            && let Some(at) = account
                .token_check_pending_at
                .as_ref()
                .or(account.token_check_read_at.as_ref())
        {
            let floor = if asker == ReadAsker::CheckNow {
                CHECK_NOW_FLOOR
            } else {
                OBSERVATION_INTERVAL
            };
            if let Some(remaining) = remaining_floor(self.wall_clock.now(), at, floor) {
                if let Some(claim) = interval.as_ref() {
                    self.schedule
                        .restart(&account.account_id, Some((claim, remaining)))?;
                }
                let confirmed = account
                    .token_check_pending_at
                    .is_none()
                    .then_some(account.credential_generation);
                return Ok(ControlFlow::Break(AccountReadAnswer::RecentPaidCheck(
                    confirmed,
                )));
            }
        }
        let folders = match self
            .account_reader
            .resolve_account_folders(account.account_id.clone())
            .await
        {
            Ok(folders) => folders,
            Err(AccountFoldersError::CredentialHomeUnavailable)
                if is_home_absent(&account.credential_home).await =>
            {
                return self
                    .store_home_missing(&account, writer)
                    .await
                    .map(ControlFlow::Continue);
            }
            Err(error) => return Err(ProviderAccountObserverError::Folders(error)),
        };
        if let Some(token_limits) = token_limits {
            let Some(reading) = self
                .read_token_limits(
                    &account,
                    token_limits,
                    folders,
                    TurnPurpose::Limits(writer, interval),
                )
                .await?
            else {
                return Ok(ControlFlow::Break(AccountReadAnswer::NotNow { last }));
            };
            return Ok(ControlFlow::Continue(reading));
        }
        // Folder resolution can outlive the interval, including an off/on in another window.
        if interval.is_some_and(|claim| claim.strong_count() == 0)
            || !self.can_read_account(&account, writer)
        {
            return Ok(ControlFlow::Break(AccountReadAnswer::NotNow { last }));
        }
        let quota_read = legs
            .quota_filing()
            .map(|filing| filing.track_read(&account.account_id));
        let reading = AccountReading {
            observation: self.observe(&account, &*legs, folders).await,
            read_at: ladder::wire_instant(self.wall_clock.now()),
        };
        // Even a failed read can spend time updating health. Release the
        // provider's original login immediately when there is nothing to file.
        if !matches!(&reading.observation, Some(ProviderObservation::Figures(_))) {
            drop(quota_read);
        }
        self.store(&account, &reading, writer).await?;
        Ok(ControlFlow::Continue(reading))
    }

    // The provider's limits read, bounded; `None` where it failed or took too long.
    async fn observe(
        &self,
        account: &RegisteredAccount,
        legs: &dyn ProviderObserveLegs,
        folders: ProviderAccountFolders,
    ) -> Option<ProviderObservation> {
        match tokio::time::timeout(
            READ_BOUND,
            legs.observe(account.account_id.clone(), folders),
        )
        .await
        {
            Ok(Ok(observation)) => Some(observation),
            Ok(Err(error)) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "an account's limits read failed"
                );
                None
            }
            Err(_elapsed) => {
                tracing::warn!("an account's limits read took too long");
                None
            }
        }
    }
}

// A backwards clock cannot make an earlier paid check due again.
fn remaining_floor(now: SystemTime, at: &WireInstant, floor: Duration) -> Option<Duration> {
    let due = SystemTime::from(at.timestamp()?).checked_add(floor)?;
    // A reservation may cover a pending handoff. Recheck large clock shifts
    // within one interval rather than trusting a distant deadline.
    due.duration_since(now)
        .ok()
        .filter(|delay| !delay.is_zero())
        .map(|delay| delay.min(floor))
}

// Whether nothing stands at `home`'s path; a link or a file in its place, or a path that cannot
// be looked at, is no missing home.
async fn is_home_absent(home: &CredentialHome) -> bool {
    let home = home.clone();
    matches!(
        run_on_blocking_thread(move || classify_credential_home(&home, None)).await,
        Ok(CredentialHomeCondition::Absent)
    )
}
