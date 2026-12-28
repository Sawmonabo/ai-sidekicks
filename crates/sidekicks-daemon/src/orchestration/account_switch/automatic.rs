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
use sidekicks_contracts::run::queue::summary::LeadTurnRetry;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::WallClock;
use sidekicks_provider::account::errors::ProviderAccountRegistryError;
use sidekicks_provider::account::observer::query_read_hold;
use sidekicks_provider::account::observer::window_store::query_usage_windows;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::account::registry::publication::{AccountPublication, DefaultChoice};
use sidekicks_provider::account::registry::record::query_registered_account;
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

mod capacity;
mod work;

// Bound the whole search, including waiting behind another read. An unavailable catalog
// leaves dispatch on its original account.
const CHOICE_BOUND: Duration = Duration::from_secs(15);

type Failure = Box<dyn Error + Send + Sync>;

pub(super) struct Automatic {
    settings: watch::Receiver<MachineSettings>,
    providers: Arc<ProviderRegistry>,
    observe: HashMap<ProviderId, Arc<dyn ProviderObserveLegs>>,
    clock: Arc<dyn WallClock>,
    started: SystemTime,
    changed: watch::Sender<()>,
    checking: KeyedLock<ProviderId>,
    stop: CancellationToken,
    pending: Mutex<HashMap<ProviderAccountId, Option<CredentialGeneration>>>,
    // A later manual selection wins even if the person chose the same account again.
    manual: Mutex<HashMap<ProviderId, SystemTime>>,
    // One refusal per participating login. A late reading of another account can make
    // a previously unavailable destination eligible after the failed run has ended.
    refused: Mutex<HashMap<ProviderAccountId, Refusal>>,
}

#[derive(Clone)]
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
    policy: AccountSwitchPolicy,
    opening: Option<Model>,
    models: HashSet<Model>,
}

struct Options {
    from: RegisteredAccount,
    models: HashSet<Model>,
    candidates: Vec<RegisteredAccount>,
}

impl AccountSwitch {
    /// Attach the daemon's existing observation and catalog sources before admitting work.
    pub(crate) fn with_automatic(
        mut self,
        settings: watch::Receiver<MachineSettings>,
        providers: Arc<ProviderRegistry>,
        observe: HashMap<ProviderId, Arc<dyn ProviderObserveLegs>>,
        clock: Arc<dyn WallClock>,
        changed: watch::Sender<()>,
    ) -> Self {
        self.automatic = Some(Automatic {
            settings,
            providers,
            observe,
            started: clock.now(),
            clock,
            changed,
            checking: KeyedLock::new(),
            stop: CancellationToken::new(),
            pending: Mutex::default(),
            manual: Mutex::default(),
            refused: Mutex::default(),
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
        self.check_changed_account(
            &window.account_id,
            window.observed_credential_generation,
            actor,
        );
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
        refused.retain(|id, _| auto.participates(id));
        if refused
            .get(&limit.provider_account_id)
            .is_some_and(|prior| prior.at > at)
        {
            return;
        }
        refused.insert(
            limit.provider_account_id.clone(),
            Refusal { retry, limit, at },
        );
        drop(refused);
        self.check_changed_account(&account, generation, actor);
    }

    // Coalesce all the windows of a single reading. At most one worker and one pending
    // generation per account, including when the catalog takes longer than another update.
    fn check_changed_account(
        self: &Arc<Self>,
        account: &ProviderAccountId,
        generation: CredentialGeneration,
        actor: &DeviceId,
    ) {
        let Some(auto) = &self.automatic else { return };
        if !auto.participates(account) || auto.stop.is_cancelled() {
            return;
        }
        let mut pending = lock(&auto.pending);
        if let Some(next) = pending.get_mut(account) {
            *next = Some(generation);
            return;
        }
        pending.insert(account.clone(), None);
        drop(pending);
        let switch = Arc::clone(self);
        let id = account.clone();
        let actor = actor.clone();
        tokio::spawn(async move {
            let Some(auto) = &switch.automatic else {
                return;
            };
            let mut expected = generation;
            loop {
                match switch.deps.accounts.read(id.clone()).await {
                    Ok(row) if row.credential_generation == expected => {
                        let policy = auto
                            .settings
                            .borrow()
                            .account_switch_policy(&row.provider)
                            .filter(|policy| {
                                policy.enabled
                                    && policy.accounts.contains(&id)
                                    && policy.accounts.len() > 1
                            })
                            .cloned();
                        if let Some(policy) = policy {
                            switch.consider(policy, None, actor.clone()).await;
                        }
                    }
                    Ok(_) | Err(ProviderAccountRegistryError::NotFound) => {}
                    Err(error) => tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "a quota update could not be matched to a registered account"
                    ),
                }
                let mut pending = lock(&auto.pending);
                if !auto.stop.is_cancelled()
                    && let Some(next) = pending.get_mut(&id).and_then(Option::take)
                {
                    expected = next;
                } else {
                    pending.remove(&id);
                    return;
                }
            }
        });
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
        for to in options.candidates {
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
                            model_for_binding(&rows, model.id.as_str(), model.larger).is_some()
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
                policy,
                opening,
                models: options.models,
            }));
            return Some((target, checking));
        }
        None
    }

    pub(super) async fn check_selection(
        &self,
        choice: &QuotaChoice,
        publication: &AccountPublication<'_>,
    ) -> Result<(), HandlerError> {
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
        if Instant::now() >= choice.deadline
            || !auto.applies(&choice.policy)
            || !choice.from.same_payer_as(&current.from)
            || !current.models.is_subset(&choice.models)
            || !current
                .candidates
                .iter()
                .any(|target| choice.to.same_payer_as(target))
        {
            return Err(HandlerError::Canceled);
        }
        Ok(())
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
        let refused = lock(&auto.refused).clone();
        let clock = Arc::clone(&auto.clock);
        let started = auto.started;
        let observer = Arc::clone(&self.deps.observer);
        self.deps
            .reads
            .read(ReadLength::Short, move |reader| -> Result<_, Failure> {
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
                let mut models = work::live_models(&snapshot, provider)?
                    .into_iter()
                    .collect::<HashSet<_>>();
                models.extend(opening);
                let mut exhausted = false;
                if let Some(refusal) = refused.get(&id)
                    && manual.is_none_or(|chosen| refusal.at > chosen)
                    && let Some(model) = work::refused_model(&snapshot, &from, refusal)?
                    && !readings
                        .capacity(&from, model.id.as_str())
                        .is_some_and(|capacity| capacity.confirms_reset(&refusal.limit, refusal.at))
                {
                    exhausted = true;
                    models.insert(model);
                }
                if !exhausted
                    && (held(&id)?
                        || !models.iter().any(|model| {
                            readings
                                .capacity(&from, model.id.as_str())
                                .and_then(|value| value.threshold_at)
                                .is_some_and(|at| manual.is_none_or(|chosen| at > chosen))
                        }))
                {
                    return Ok(None);
                }
                let mut candidates = Vec::new();
                for candidate in &policy.accounts {
                    if candidate == &id {
                        continue;
                    }
                    let Some(account) = query_registered_account(&snapshot, candidate)? else {
                        continue;
                    };
                    if account.provider != *provider
                        || !authenticated(&account)
                        || held(candidate)?
                        || from
                            .observed_identity
                            .same_user_and_workspace(&account.observed_identity)
                            == Some(true)
                    {
                        continue;
                    }
                    let mut weekly_reset: Option<SystemTime> = None;
                    let eligible = models.iter().all(|model| {
                        let model = model.id.as_str();
                        let Some(target) = readings.capacity(&account, model) else {
                            return false;
                        };
                        if target.threshold_at.is_some() || !readings.covers(&from, &account, model)
                        {
                            return false;
                        }
                        if let Some(limit) = refused.get(candidate)
                            && limit.limit.credential_generation == account.credential_generation
                            && !target.confirms_reset(&limit.limit, limit.at)
                        {
                            return false;
                        }
                        if let Some(reset) = target.weekly_reset {
                            weekly_reset =
                                Some(weekly_reset.map_or(reset, |other| other.min(reset)));
                        }
                        true
                    });
                    if eligible {
                        candidates.push((weekly_reset, account));
                    }
                }
                if policy.preference == AccountSwitchPreference::SoonestReset {
                    candidates.sort_by_key(|(reset, _)| (reset.is_none(), *reset));
                }
                Ok(Some(Options {
                    from,
                    models,
                    candidates: candidates.into_iter().map(|(_, account)| account).collect(),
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
        let same = current.account_id == source.account_id
            || current
                .observed_identity
                .same_user_and_workspace(&source.observed_identity)
                == Some(true);
        if !capacity.available()
            || !readings.covers(&source, &current, model)
            || same && !capacity.confirms_reset(signal, failed_at)
            || lock(&auto.refused)
                .get(&current.account_id)
                .is_some_and(|refusal| {
                    refusal.limit.credential_generation == current.credential_generation
                        && !capacity.confirms_reset(&refusal.limit, refusal.at)
                })
        {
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
