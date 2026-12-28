//! Automatic choices use the same publication, home hold and driver handoff as an explicit
//! choice. Only check a candidate's catalog after the stored readings justify a move.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
use sidekicks_contracts::machine::settings::{
    AccountSwitchPolicy, AccountSwitchPreference, MachineSettings,
};
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountId, ProviderAccountUsageWindow,
};
use sidekicks_contracts::provider::driver::usage_limit::ProviderUsageLimitSignal;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::summary::LeadTurnRetry;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::WallClock;
use sidekicks_provider::account::errors::ProviderAccountRegistryError;
use sidekicks_provider::account::observer::query_read_hold;
use sidekicks_provider::account::observer::window_store::query_usage_windows;
use sidekicks_provider::account::registry::publication::{AccountPublication, DefaultChoice};
use sidekicks_provider::account::registry::quota::QuotaGuard;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::registry::{CurrentAccountMark, RegisteredAccount};
use sidekicks_provider::account::resolver::select_current_account;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::capabilities::model_for_binding;
use sidekicks_provider::driver::contract::account::ProviderObserveLegs;
use sidekicks_provider::driver::contract::params_and_results::ListModelsParams;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use self::capacity::{Readings, authenticated, instant};
use self::work::Model;
use super::{AccountSwitch, SwitchTarget};
use crate::daemon::machine_settings::file::MachineSettingsFile;

mod capacity;
mod work;

// Bound the whole search, including waiting behind another read. An unavailable catalog
// leaves dispatch on its original account.
const CHOICE_BOUND: Duration = Duration::from_secs(15);

type Failure = Box<dyn Error + Send + Sync>;

pub(super) struct Automatic {
    settings: watch::Receiver<MachineSettings>,
    settings_file: Arc<MachineSettingsFile>,
    providers: Arc<ProviderRegistry>,
    observe: HashMap<ProviderId, Arc<dyn ProviderObserveLegs>>,
    clock: Arc<dyn WallClock>,
    started: SystemTime,
    changed: watch::Sender<()>,
    checking: KeyedLock<ProviderId>,
    stop: CancellationToken,
    pending: Mutex<HashMap<Update, bool>>,
    // A later manual selection wins even if the person chose the same account again.
    manual: Mutex<HashMap<ProviderId, SystemTime>>,
    // A later failure on another model or pin must not hide an earlier refusal.
    refused: Arc<Mutex<HashMap<RunId, Refusal>>>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Update {
    Reading(ProviderAccountId, CredentialGeneration),
    Resync(ProviderId),
}

#[derive(Clone, PartialEq, Eq)]
struct Refusal {
    retry: LeadTurnRetry,
    limit: ProviderUsageLimitSignal,
    at: SystemTime,
}

/// The exact choice authorized before checking the destination catalog.
pub(crate) struct QuotaChoice {
    pub(super) from: RegisteredAccount,
    pub(super) to: RegisteredAccount,
    pub(super) deadline: Instant,
    prior: Weak<DefaultChoice>,
    ranked: Vec<(ProviderAccountId, CredentialGeneration)>,
    policy: AccountSwitchPolicy,
    opening: Option<Model>,
    models: HashSet<Model>,
}

struct Options {
    from: RegisteredAccount,
    models: HashSet<Model>,
    candidates: Vec<Candidate>,
    guard: QuotaGuard,
}

struct Candidate {
    account: RegisteredAccount,
    after: Option<SystemTime>,
}

impl AccountSwitch {
    /// Attach the daemon's existing observation and catalog sources before admitting work.
    pub(crate) fn with_automatic(
        mut self,
        settings: watch::Receiver<MachineSettings>,
        settings_file: Arc<MachineSettingsFile>,
        providers: Arc<ProviderRegistry>,
        observe: HashMap<ProviderId, Arc<dyn ProviderObserveLegs>>,
        clock: Arc<dyn WallClock>,
        changed: watch::Sender<()>,
    ) -> Self {
        self.automatic = Some(Automatic {
            settings,
            settings_file,
            providers,
            observe,
            started: clock.now(),
            clock,
            changed,
            checking: KeyedLock::new(),
            stop: CancellationToken::new(),
            pending: Mutex::default(),
            manual: Mutex::default(),
            refused: Arc::default(),
        });
        self
    }

    /// Stop scheduling decisions. A committed switch still settles through its driver.
    pub(crate) fn stop_automatic(&self) {
        if let Some(auto) = &self.automatic {
            auto.stop.cancel();
        }
    }

    pub(super) fn remember_manual_choice(&self, provider: &ProviderId) {
        if let Some(auto) = &self.automatic {
            lock(&auto.manual).insert(provider.clone(), auto.clock.now());
        }
    }

    pub(super) fn before_opening(
        self: Arc<Self>,
        session_id: SessionId,
        binding: &AgentProviderBinding,
        actor: &DeviceId,
    ) -> Option<BoxFuture<'static, ()>> {
        let auto = self.automatic.as_ref()?;
        let policy = auto
            .settings
            .borrow()
            .account_switch_policy(&binding.provider_name)
            .filter(|policy| policy.enabled && policy.accounts.len() > 1)?
            .clone();
        let model = Model::new(session_id, binding);
        let actor = actor.clone();
        Some(async move { self.consider(policy, Some(model), actor).await }.boxed())
    }

    pub(super) fn windows_changed(
        self: &Arc<Self>,
        window: &ProviderAccountUsageWindow,
        actor: &DeviceId,
    ) {
        let Some(auto) = &self.automatic else { return };
        auto.changed.send_replace(());
        if auto.participates(&window.account_id) {
            self.schedule(
                Update::Reading(
                    window.account_id.clone(),
                    window.observed_credential_generation,
                ),
                actor,
            );
        }
    }

    pub(super) fn resync_quota(self: &Arc<Self>, actor: &DeviceId) {
        let Some(auto) = &self.automatic else { return };
        auto.changed.send_replace(());
        for policy in &auto.settings.borrow().account_switching {
            if policy.enabled && policy.accounts.len() > 1 {
                self.schedule(Update::Resync(policy.provider.clone()), actor);
            }
        }
    }

    /// A live provider refusal can arrive before the next full account reading.
    pub(crate) fn quota_refused(
        self: &Arc<Self>,
        retry: LeadTurnRetry,
        limit: ProviderUsageLimitSignal,
        failed_at: &WireInstant,
        actor: &DeviceId,
    ) {
        let Some(auto) = &self.automatic else { return };
        let Some(at) = instant(failed_at) else { return };
        let account = limit.provider_account_id.clone();
        let generation = limit.credential_generation;
        if !auto.participates(&account) {
            return;
        }
        let mut refused = lock(&auto.refused);
        refused.retain(|_, item| auto.participates(&item.limit.provider_account_id));
        if refused
            .get(&retry.run_id)
            .is_some_and(|prior| prior.at >= at)
        {
            return;
        }
        refused.insert(retry.run_id, Refusal { retry, limit, at });
        drop(refused);
        self.schedule(Update::Reading(account, generation), actor);
    }

    // Coalesce windows and missed notices. One worker and at most one further pass
    // per login or resync, including when another notice arrives during a catalog read.
    fn schedule(self: &Arc<Self>, update: Update, actor: &DeviceId) {
        let Some(auto) = &self.automatic else { return };
        if auto.stop.is_cancelled() {
            return;
        }
        let mut pending = lock(&auto.pending);
        if let Some(again) = pending.get_mut(&update) {
            *again = true;
            return;
        }
        pending.insert(update.clone(), false);
        drop(pending);
        let switch = Arc::clone(self);
        let actor = actor.clone();
        tokio::spawn(async move {
            let Some(auto) = &switch.automatic else {
                return;
            };
            loop {
                if let Some(policy) = switch.updated_policy(auto, &update).await {
                    switch.consider(policy, None, actor.clone()).await;
                }
                let mut pending = lock(&auto.pending);
                if auto.stop.is_cancelled() || !pending.get_mut(&update).is_some_and(std::mem::take)
                {
                    pending.remove(&update);
                    return;
                }
            }
        });
    }

    async fn updated_policy(
        &self,
        auto: &Automatic,
        update: &Update,
    ) -> Option<AccountSwitchPolicy> {
        let provider = match update {
            Update::Resync(provider) => provider.clone(),
            Update::Reading(id, generation) => match self.deps.accounts.read(id.clone()).await {
                Ok(row) if row.credential_generation == *generation => row.provider,
                Ok(_) | Err(ProviderAccountRegistryError::NotFound) => return None,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "a quota update could not be matched to a registered account"
                    );
                    return None;
                }
            },
        };
        let settings = auto.settings.borrow();
        let policy = settings.account_switch_policy(&provider)?;
        if !policy.enabled
            || policy.accounts.len() < 2
            || matches!(update, Update::Reading(id, _) if !policy.accounts.contains(id))
        {
            return None;
        }
        Some(policy.clone())
    }

    // Keep catalog work outside the provider writer. A manual switch never waits behind it.
    async fn consider(
        self: &Arc<Self>,
        policy: AccountSwitchPolicy,
        opening: Option<Model>,
        actor: DeviceId,
    ) {
        let Some(auto) = &self.automatic else { return };
        let deadline = Instant::now() + CHOICE_BOUND;
        let choose = self.choose(auto, policy, opening, deadline);
        let choice = tokio::select! {
            () = auto.stop.cancelled() => return,
            result = tokio::time::timeout_at(deadline, choose) => result,
        };
        let Ok(Some((target, _checking))) = choice else {
            return;
        };
        if let Err(error) = self.make_current(target, actor).await
            && !matches!(error, HandlerError::Canceled)
        {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "an automatic account change could not be applied"
            );
        }
    }

    async fn choose<'a>(
        &self,
        auto: &'a Automatic,
        policy: AccountSwitchPolicy,
        opening: Option<Model>,
        deadline: Instant,
    ) -> Option<(SwitchTarget, KeyHold<'a, ProviderId>)> {
        let provider = &policy.provider;
        if !self.deps.switch_legs.contains_key(provider) {
            return None;
        }
        let prior = self.deps.accounts.publication().await.automatic(provider)?;
        let checking = auto.checking.acquire(provider.clone()).await;
        if !auto.applies(&policy)
            || !self
                .deps
                .accounts
                .publication()
                .await
                .is_latest(provider, &prior)
        {
            return None;
        }
        let options = match self.options(auto, &policy, opening.as_ref()).await {
            Ok(Some(options)) => options,
            Ok(None) => return None,
            Err(error) => {
                tracing::warn!(
                    error = &*error as &(dyn Error + 'static),
                    "could not compare provider account capacities"
                );
                return None;
            }
        };
        let driver = auto.providers.lookup(provider).ok()?;
        let mut ranked = Vec::new();
        for Candidate { account: to, .. } in options.candidates {
            ranked.push((to.account_id.clone(), to.credential_generation));
            if self.deps.accounts_in_flight.is_in_flight(&to.account_id) {
                continue;
            }
            let mut supported = true;
            for session_id in options
                .models
                .iter()
                .map(|model| model.session_id)
                .collect::<HashSet<_>>()
            {
                let models = driver
                    .list_models(ListModelsParams {
                        session_id: Some(session_id),
                        independent_agent: None,
                        provider_account_id: Some(to.account_id.clone()),
                    })
                    .await;
                if !models.is_ok_and(|rows| {
                    options
                        .models
                        .iter()
                        .filter(|model| model.session_id == session_id)
                        .all(|model| {
                            model_for_binding(&rows, model.id.as_str(), model.larger.is_some())
                                .is_some_and(|row| {
                                    model.larger.is_none_or(|requested| {
                                        row.context_window.is_some_and(|size| size >= requested)
                                    })
                                })
                        })
                }) {
                    supported = false;
                    break;
                }
            }
            if !supported {
                continue;
            }
            let target = SwitchTarget::Automatic(Box::new(QuotaChoice {
                from: options.from,
                to,
                deadline,
                prior,
                ranked,
                policy,
                opening,
                models: options.models,
            }));
            return Some((target, checking));
        }
        None
    }

    pub(super) async fn commit_selection(
        &self,
        choice: &QuotaChoice,
        publication: &AccountPublication<'_>,
    ) -> Result<CurrentAccountMark, HandlerError> {
        let auto = self.automatic.as_ref().ok_or(HandlerError::Canceled)?;
        let provider = &choice.policy.provider;
        if !publication.is_latest(provider, &choice.prior) || !auto.applies(&choice.policy) {
            return Err(HandlerError::Canceled);
        }
        let current = self
            .options(auto, &choice.policy, choice.opening.as_ref())
            .await
            .map_err(HandlerError::Internal)?
            .ok_or(HandlerError::Canceled)?;
        let ranked = current
            .candidates
            .get(..choice.ranked.len())
            .ok_or(HandlerError::Canceled)?;
        let target = ranked.last().ok_or(HandlerError::Canceled)?;
        if Instant::now() >= choice.deadline
            || !auto.applies(&choice.policy)
            || !choice.from.same_payer_as(&current.from)
            || !current.models.is_subset(&choice.models)
            || !choice.to.same_payer_as(&target.account)
            || !ranked
                .iter()
                .zip(&choice.ranked)
                .all(|(candidate, (id, generation))| {
                    candidate.account.account_id == *id
                        && candidate.account.credential_generation == *generation
                })
        {
            return Err(HandlerError::Canceled);
        }
        // Serialize only the registry write with a policy change. The settings lock
        // is released before publication, driver work or any follower callbacks.
        auto.settings_file
            .commit_if_policy_matches(&choice.policy, async {
                if Instant::now() >= choice.deadline
                    || auto.stop.is_cancelled()
                    || !self
                        .deps
                        .observer
                        .allows_ordinary_usage(&target.account, target.after)
                {
                    return Err(HandlerError::Canceled);
                }
                self.deps
                    .accounts
                    .make_current(
                        &choice.to.account_id,
                        provider,
                        false,
                        Some((&choice.from, choice.to.credential_generation, current.guard)),
                    )
                    .await?
                    .ok_or(HandlerError::Canceled)
            })
            .await?
            .ok_or(HandlerError::Canceled)?
    }

    async fn options(
        &self,
        auto: &Automatic,
        policy: &AccountSwitchPolicy,
        opening: Option<&Model>,
    ) -> Result<Option<Options>, Failure> {
        let Some(legs) = auto.observe.get(&policy.provider).cloned() else {
            return Ok(None);
        };
        let policy = policy.clone();
        let opening = opening.cloned();
        let manual = lock(&auto.manual).get(&policy.provider).copied();
        let refused = Arc::clone(&auto.refused);
        let damaged = Arc::clone(&self.deps.read_damaged_from_sequence);
        let clock = Arc::clone(&auto.clock);
        let started = auto.started;
        let observer = Arc::clone(&self.deps.observer);
        self.deps
            .reads
            .read(ReadLength::Short, move |reader| -> Result<_, Failure> {
                let recorded = lock(&refused).clone();
                let snapshot = reader.unchecked_transaction()?;
                let provider = &policy.provider;
                let CurrentProviderAccount::Current(id) =
                    select_current_account(&snapshot, provider)?
                else {
                    return Ok(None);
                };
                if !policy.accounts.contains(&id) {
                    return Ok(None);
                }
                let Some(from) = query_registered_account(&snapshot, &id)?.filter(authenticated)
                else {
                    return Ok(None);
                };
                let windows = query_usage_windows(&snapshot, Some(provider), None)?;
                let now = clock.now();
                let held = |account| -> Result<bool, Failure> {
                    Ok(query_read_hold(&snapshot, account)?
                        .as_ref()
                        .and_then(instant)
                        .is_some_and(|until| until > now))
                };
                let readings = Readings {
                    legs: legs.as_ref(),
                    windows: &windows,
                    now,
                    started,
                    observer: &observer,
                    policy: &policy,
                };
                let mut pending = recorded.clone();
                pending.retain(|_, refusal| {
                    refusal.limit.provider_account_id == id
                        && refusal.limit.credential_generation == from.credential_generation
                        && manual.is_none_or(|chosen| refusal.at > chosen)
                });
                let work = work::read(&snapshot, provider, damaged.as_ref(), &pending)?;
                pending.retain(|run, refusal| {
                    work.stopped.get(run).is_some_and(|model| {
                        !observer.allows_ordinary_usage(&from, Some(refusal.at))
                            || !readings.capacity(&from, model.id.as_str()).is_some_and(
                                |capacity| capacity.restores(&refusal.limit, refusal.at, false),
                            )
                    })
                });
                // Retire only the version we read. A concurrent retry can already have
                // failed on a new generation by the time this snapshot is resolved.
                lock(&refused).retain(|run, item| {
                    item.limit.provider_account_id != id
                        || pending.contains_key(run)
                        || recorded.get(run) != Some(item)
                });
                let mut models = work.live;
                models.extend(opening);
                models.extend(pending.keys().map(|run| work.stopped[run].clone()));
                let threshold = if held(&id)? {
                    None
                } else {
                    models
                        .iter()
                        .filter_map(|model| {
                            readings.capacity(&from, model.id.as_str())?.threshold_at
                        })
                        .filter(|at| manual.is_none_or(|chosen| *at > chosen))
                        .max()
                };
                if pending.is_empty() && threshold.is_none() {
                    return Ok(None);
                }
                let trigger = threshold
                    .into_iter()
                    .chain(pending.values().map(|item| item.at))
                    .max();
                let mut candidates = Vec::new();
                for candidate in &policy.accounts {
                    if candidate == &id {
                        continue;
                    }
                    let Some(account) = query_registered_account(&snapshot, candidate)? else {
                        continue;
                    };
                    if account.provider != *provider || !authenticated(&account) || held(candidate)?
                    {
                        continue;
                    }
                    let distinct = match from
                        .observed_identity
                        .same_user_and_workspace(&account.observed_identity)
                    {
                        Some(true) => continue,
                        Some(false) => true,
                        None => false,
                    };
                    let required = if distinct { None } else { trigger };
                    let mut after = required;
                    let mut weekly_reset: Option<SystemTime> = None;
                    let eligible = models.iter().all(|model| {
                        let Some(target) = readings.capacity(&account, model.id.as_str()) else {
                            return false;
                        };
                        if target.threshold_at.is_some()
                            || !readings.covers(&from, &target, distinct, model.id.as_str())
                            || required.is_some_and(|at| !target.newer_than(at))
                            || pending.iter().any(|(run, refusal)| {
                                work.stopped.get(run) == Some(model)
                                    && !target.restores(&refusal.limit, refusal.at, distinct)
                            })
                        {
                            return false;
                        }
                        if !readings.clears_prior(
                            &account,
                            model.id.as_str(),
                            &target,
                            &recorded,
                            &mut after,
                        ) {
                            return false;
                        }
                        if let Some(reset) = target.weekly_reset {
                            weekly_reset =
                                Some(weekly_reset.map_or(reset, |other| other.min(reset)));
                        }
                        true
                    });
                    if eligible && observer.allows_ordinary_usage(&account, after) {
                        candidates.push((weekly_reset, Candidate { account, after }));
                    }
                }
                if policy.preference == AccountSwitchPreference::SoonestReset {
                    candidates.sort_by_key(|(reset, _)| (reset.is_none(), *reset));
                }
                if candidates.is_empty() {
                    return Ok(None);
                }
                Ok(Some(Options {
                    guard: QuotaGuard::read(&snapshot, provider, &policy.accounts)?,
                    from,
                    models,
                    candidates: candidates
                        .into_iter()
                        .map(|(_, candidate)| candidate)
                        .collect(),
                }))
            })
            .await
    }

    /// Confirm fresh capacity on the current payer. A reset needs provider evidence after
    /// the refusal and any named reset, even when that time has already passed.
    pub(crate) async fn ready_account(
        &self,
        signal: &ProviderUsageLimitSignal,
        model: &str,
        failed_at: &WireInstant,
    ) -> Option<(ProviderAccountId, CredentialGeneration)> {
        let auto = self.automatic.as_ref()?;
        let failed_at = instant(failed_at)?;
        let account = signal.provider_account_id.clone();
        let result = self
            .deps
            .reads
            .read(ReadLength::Short, move |reader| -> Result<_, Failure> {
                let snapshot = reader.unchecked_transaction()?;
                let Some(source) = query_registered_account(&snapshot, &account)? else {
                    return Ok(None);
                };
                let CurrentProviderAccount::Current(id) =
                    select_current_account(&snapshot, &source.provider)?
                else {
                    return Ok(None);
                };
                let Some(current) = query_registered_account(&snapshot, &id)? else {
                    return Ok(None);
                };
                let windows = query_usage_windows(&snapshot, Some(&source.provider), None)?;
                let hold = query_read_hold(&snapshot, &id)?;
                Ok(Some((source, current, windows, hold)))
            })
            .await;
        let (source, current, windows, hold) = match result {
            Ok(result) => result?,
            Err(error) => {
                tracing::warn!(
                    error = &*error as &(dyn Error + 'static),
                    "could not verify capacity for a stopped chat"
                );
                return None;
            }
        };
        if source.credential_generation != signal.credential_generation
            || hold
                .as_ref()
                .and_then(instant)
                .is_some_and(|until| until > auto.clock.now())
        {
            return None;
        }
        let policy = auto
            .settings
            .borrow()
            .account_switch_policy(&source.provider)
            .filter(|p| p.auto_continue)?
            .clone();
        let readings = Readings {
            legs: auto.observe.get(&source.provider)?.as_ref(),
            windows: &windows,
            now: auto.clock.now(),
            started: auto.started,
            observer: &self.deps.observer,
            policy: &policy,
        };
        let capacity = readings.capacity(&current, model)?;
        let distinct = current.account_id != source.account_id
            && current
                .observed_identity
                .same_user_and_workspace(&source.observed_identity)
                == Some(false);
        if !readings.covers(&source, &capacity, distinct, model)
            || !capacity.restores(signal, failed_at, distinct)
        {
            return None;
        }
        let mut after = (!distinct).then_some(failed_at);
        if !readings.clears_prior(&current, model, &capacity, &lock(&auto.refused), &mut after) {
            return None;
        }
        if !self.deps.observer.allows_ordinary_usage(&current, after) {
            return None;
        }
        Some((current.account_id, current.credential_generation))
    }
}

impl Automatic {
    fn participates(&self, id: &ProviderAccountId) -> bool {
        self.settings
            .borrow()
            .account_switching
            .iter()
            .any(|policy| {
                policy.enabled && policy.accounts.len() > 1 && policy.accounts.contains(id)
            })
    }

    fn applies(&self, policy: &AccountSwitchPolicy) -> bool {
        !self.stop.is_cancelled()
            && self
                .settings
                .borrow()
                .account_switch_policy(&policy.provider)
                == Some(policy)
    }
}
