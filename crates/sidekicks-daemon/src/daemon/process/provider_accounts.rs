//! The provider account plane at the daemon's start: the account registry, the accounts reader the
//! drivers resolve folders through, the token custody and its sweep of what a stop left, the sweep
//! of what each provider's stopped sign-in move left, the background sweep of the homes a stop left
//! minted for new accounts, the background setup of each registered account's home, the background
//! observer over each provider's own legs, the sign-in broker and the sources the
//! `provider.account.*` methods act through, the current-account switch, and the machine's wake
//! helper where the system has one; and, once the recovery pass has run, the observer's schedule,
//! its follow of each metered turn and each run's end, the publishing of each quota reading the
//! window projection keeps, and the move of each session a stop left on another account than its
//! provider's current one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize as _;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::usage::{
    UsageRateLimitUpdatedPayload, UsageTokenCountRecordedPayload,
};
use sidekicks_contracts::machine::settings::MachineSettings;
use sidekicks_contracts::provider::account::record::{
    PROVIDER_QUOTA_DEFAULT_LIMIT_ID, ProviderAccountNotification,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::transcript::run_facts::RunStateEventType;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeSignedInt;
use sidekicks_platforms::{Spawner, WallClock, wake_helper};
use sidekicks_provider::account::credential_home::ACCOUNT_SIGN_OUT_BOUND;
use sidekicks_provider::account::errors::ProviderAccountRegistryError;
use sidekicks_provider::account::home_lock::AccountHomeLock;
use sidekicks_provider::account::observer::window_store::read_usage_windows;
use sidekicks_provider::account::observer::{
    AccountLiveTurns, AccountTurnObserver, ProviderAccountObserver, ProviderAccountObserverDeps,
};
use sidekicks_provider::account::registry::ProviderAccountRegistry;
use sidekicks_provider::account::registry::publication::AccountUpdate;
use sidekicks_provider::account::resolver::ProviderAccounts;
use sidekicks_provider::account::sign_in::{
    AccountsInFlight, ProviderAccountNotificationPublisher, ProviderSignInBroker,
    SignedInAccountWatcher,
};
use sidekicks_provider::account::token_custody::{ProviderTokenCustody, ProviderTokenSweepError};
use sidekicks_provider::account::wake_helper::{MachineWakeHelper, SystemWakeHelper};
use sidekicks_provider::driver::contract::account::{
    ProviderAccountLegs, ProviderHomeSetupLegs, ProviderMemoryImportLegs, ProviderObserveLegs,
    ProviderSignInLegs, ProviderSwitchLegs, ProviderTokenLimitsLegs, ProviderTokenStatusLegs,
    ProviderWindowTurnLegs,
};
use sidekicks_provider::driver::ports::RequestHeldListener;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::{ProviderAccountReader, ProviderDescriptorLookup};
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_queue::provider_session::account_starts::SessionAccountStarts;
use sidekicks_recovery::account_homes::LeftoverMintedHomes;
use sidekicks_session::run::binding_cursors::RunBindingCursors;
use sidekicks_session::usage_record::UsageRecord;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::credential_store::SecretKeychain;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::appender::SessionEventAppender;
use sidekicks_store::events::session::followers::{
    CommittedEvent, FollowerAttachment, SessionEventFollowers,
};
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use tokio::runtime::Handle;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio_util::task::task_tracker::TaskTrackerToken;

use crate::daemon::machine_settings::account::{UpdateMaintenance, account_maintenance};
use crate::daemon::process::start::error::DaemonStartError;
use crate::daemon::process::stop::{DaemonStopFailure, end_start_tasks};
use crate::ipc::handlers::provider_account::ProviderAccountMethodSources;
use crate::ipc::handlers::provider_account::notifications::ProviderAccountNotifications;
use crate::orchestration::account_switch::follow::SwitchAccountStarts;
use crate::orchestration::account_switch::move_record::SessionAccountMoveRecord;
use crate::orchestration::account_switch::{AccountSwitch, AccountSwitchDeps};

// What the background sweep of new accounts' homes does, as a stop that ends it names it.
const MINTED_HOME_SWEEP_TASK: &str = "sweep of the homes a stop left minted for new accounts";

// The wake helper's program, which the service ships beside its own.
const WAKE_HELPER_PROGRAM_NAME: &str = "sidekicks-wake-helper";

/// What the account plane is built from.
pub(crate) struct ProviderAccountPlaneStart<'start> {
    /// Changes of the attached roots that the providers keep in their own account settings.
    pub(crate) project_changes: watch::Receiver<()>,
    /// The settings all accounts follow.
    pub(crate) settings: watch::Receiver<MachineSettings>,
    /// The daemon's one read pool.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// The daemon's one database writer.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// The daemon's data folder, absolute, where each account's home is minted.
    pub(crate) data_folder: &'start Path,
    /// The daemon's keychain service for provider tokens.
    pub(crate) provider_tokens: Arc<dyn SecretKeychain>,
    /// Every driver, whose account legs the plane acts through.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// The usage record, which takes each limits read's quota windows.
    pub(crate) usage: Arc<UsageRecord>,
    /// Each run's binding cursors, which tell the runs live on an account.
    pub(crate) binding_cursors: Arc<RunBindingCursors>,
    /// The daemon's one scheduler, which runs the observer's reads and window starts.
    pub(crate) scheduler: Arc<Scheduler>,
    /// The daemon's wall clock.
    pub(crate) clock: Arc<dyn WallClock>,
    /// This machine's own device, whose sign-in may take the provider's callback here.
    pub(crate) machine_device_id: DeviceId,
    /// The thread every child starts on, the wake helper's administrator prompt among them.
    pub(crate) spawner: Spawner,
    /// The daemon's own program, beside which the wake helper's program is shipped.
    pub(crate) daemon_program: &'start Path,
    /// The sessions' provider processes, whose level control a switch moves a level through.
    pub(crate) provider_sessions: Arc<ProviderSessions>,
    /// Where a switch's settlements are appended.
    pub(crate) appender: Arc<SessionEventAppender>,
    /// The last good point of each session whose history is damaged.
    pub(crate) read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// The drivers' registration of the repricing's intake, which the observer hands each
    /// window-start turn to.
    pub(crate) request_held: Arc<PortRegistration<Arc<dyn RequestHeldListener>>>,
    /// Finds the descriptor of a registered provider by its id, which names its accounts' folders.
    pub(crate) find_descriptor: ProviderDescriptorLookup,
    /// The daemon's start in its stored form, which the observer's window-start rows record.
    pub(crate) daemon_started_at: WireInstant,
}

/// The account plane, built before the socket serves.
pub(crate) struct ProviderAccountPlane {
    /// Holds a configured account through a launch or a hook.
    pub(crate) starts: Arc<dyn SessionAccountStarts>,
    /// The accounts reader, which the drivers' port takes.
    pub(crate) reader: Arc<dyn ProviderAccountReader>,
    /// The account registry, which the drivers' account legs take through their port.
    pub(crate) registry: Arc<ProviderAccountRegistry>,
    /// The record of each session a driver moves onto another account outside a switch, which
    /// the drivers' port takes.
    pub(crate) account_move_record: Arc<SessionAccountMoveRecord>,
    /// The one lock on account homes every act in a home holds, which the drivers' port takes.
    pub(crate) home_lock: Arc<AccountHomeLock>,
    /// What the `provider.account.*` methods act through.
    pub(crate) methods: ProviderAccountMethodSources,
    /// The machine's shared account maintenance settings.
    pub(crate) update_maintenance: UpdateMaintenance,
    /// The wake helper the status method reports on machines with one.
    pub(crate) wake_helper: Option<Arc<dyn MachineWakeHelper>>,
    /// The background observer, started once the recovery pass has run.
    pub(crate) observation: ProviderAccountObservation,
}

/// Each provider's account legs, and each act they offer, by provider.
#[derive(Default)]
pub(super) struct ProviderAccountLegSet {
    /// Every provider's account legs.
    pub(super) account: HashMap<ProviderId, Arc<dyn ProviderAccountLegs>>,
    /// The limits reads the providers offer.
    pub(super) observe: HashMap<ProviderId, Arc<dyn ProviderObserveLegs>>,
    /// The memory imports the providers offer.
    pub(super) memory_import: HashMap<ProviderId, Arc<dyn ProviderMemoryImportLegs>>,
    /// The moves of running sessions onto another account the providers offer.
    pub(super) switch: HashMap<ProviderId, Arc<dyn ProviderSwitchLegs>>,
    /// The throwaway window-start turns the providers offer.
    pub(super) window_turn: HashMap<ProviderId, Arc<dyn ProviderWindowTurnLegs>>,
    /// The pasted-token limits reads by a turn the providers offer.
    pub(super) token_limits: HashMap<ProviderId, Arc<dyn ProviderTokenLimitsLegs>>,
    /// The interactive sign-ins the providers offer.
    pub(super) sign_in: HashMap<ProviderId, Arc<dyn ProviderSignInLegs>>,
    /// The pasted-token status reads the providers offer.
    pub(super) token_status: HashMap<ProviderId, Arc<dyn ProviderTokenStatusLegs>>,
    /// The setups of each account's home at the start the providers offer.
    pub(super) home_setup: HashMap<ProviderId, Arc<dyn ProviderHomeSetupLegs>>,
}

// A retained service may only be able to confirm its current account after rejoining.
struct PendingRemovals {
    failure: ProviderTokenSweepError,
    tokens: Arc<ProviderTokenCustody>,
    providers: Arc<ProviderRegistry>,
}

/// The background observer, and its follow of each metered turn and each quota reading once
/// started, beside the sign-ins and the sweep of new accounts' homes the stop ends, the switch
/// that moves the sessions a stop left behind and the legs that join the processes it left running.
pub(crate) struct ProviderAccountObservation {
    observer: Arc<ProviderAccountObserver>,
    usage_events: Option<FollowerAttachment>,
    sign_in: Arc<ProviderSignInBroker>,
    account_switch: Arc<AccountSwitch>,
    machine_device_id: DeviceId,
    // The window projection's reads, and where each reading it keeps goes out.
    reads: Arc<DatabaseReadPool>,
    publisher: Arc<ProviderAccountNotifications>,
    // The start's sweep of the homes a stop left minted for new accounts, until the stop ends it.
    minted_home_sweep: Option<JoinHandle<()>>,
    // The start's setup of each registered account's home, until it ends or the stop ends it.
    home_setup: JoinHandle<()>,
    // The switch's follow of each current account the notices show able to run, once started.
    signed_in_follow: Option<JoinHandle<()>>,
    // The accounts and every provider's account legs, which the start's join of the lasting
    // processes a stop left reads.
    accounts: Arc<ProviderAccountRegistry>,
    account_legs: HashMap<ProviderId, Arc<dyn ProviderAccountLegs>>,
    // That join, run beside the start once it began; a home's first use shares the join of its
    // service, so nothing waits on this task.
    kept_joins: Option<JoinHandle<()>>,
    pending_removals: Option<PendingRemovals>,
}

/// Builds the account plane over `start` and sweeps the provider tokens a stop left, then what
/// each provider's stopped sign-in move left, and begins in the background the sweep of the homes
/// a stop left minted for new accounts and the setup of each registered account's home, which the
/// start never waits on; a failed sweep or setup is logged, and the next start sweeps what it left.
/// Runs inside the daemon's runtime.
pub(crate) async fn build_provider_account_plane(
    start: ProviderAccountPlaneStart<'_>,
) -> ProviderAccountPlane {
    let ProviderAccountPlaneStart {
        project_changes,
        settings,
        reads,
        writer,
        data_folder,
        provider_tokens,
        providers,
        usage,
        binding_cursors,
        scheduler,
        clock,
        machine_device_id,
        spawner,
        daemon_program,
        provider_sessions,
        appender,
        read_damaged_from_sequence,
        request_held,
        find_descriptor,
        daemon_started_at,
    } = start;
    let wake_helper = wake_helper().map(|helper| {
        Arc::new(SystemWakeHelper::new(
            helper,
            spawner.clone(),
            daemon_program.with_file_name(WAKE_HELPER_PROGRAM_NAME),
        )) as Arc<dyn MachineWakeHelper>
    });
    let publisher = Arc::new(ProviderAccountNotifications::new());
    let registry = Arc::new(
        ProviderAccountRegistry::new(
            Arc::clone(&reads),
            Arc::clone(&writer),
            data_folder.to_path_buf(),
            Arc::clone(&find_descriptor),
        )
        .with_notification_publisher(Arc::clone(&publisher) as _),
    );
    let reader: Arc<dyn ProviderAccountReader> = Arc::new(ProviderAccounts::new(
        &registry,
        Arc::clone(&provider_tokens),
    ));
    let ProviderAccountLegSet {
        account: account_legs,
        observe: observe_legs,
        memory_import: memory_import_legs,
        switch: switch_legs,
        window_turn: window_turn_legs,
        token_limits: token_limits_legs,
        sign_in: sign_in_legs,
        token_status: token_status_legs,
        home_setup: home_setup_legs,
    } = collect_provider_account_legs(&providers);
    let token_custody = Arc::new(ProviderTokenCustody::new(
        Arc::clone(&registry),
        provider_tokens,
        token_status_legs,
    ));
    let pending_removals = token_custody.sweep(&providers).await.err().map(|failure| {
        tracing::warn!(
            error = &failure as &(dyn std::error::Error + 'static),
            "some provider credentials remain pending cleanup"
        );
        PendingRemovals {
            failure,
            tokens: Arc::clone(&token_custody),
            providers: Arc::clone(&providers),
        }
    });
    let home_lock = Arc::new(AccountHomeLock::default());
    let accounts_in_flight = Arc::new(AccountsInFlight::default());
    let live_turns: Arc<dyn AccountLiveTurns> = Arc::clone(&binding_cursors) as _;
    let observer = Arc::new(ProviderAccountObserver::new(ProviderAccountObserverDeps {
        settings,
        registry: Arc::clone(&registry),
        account_reader: Arc::clone(&reader),
        legs: observe_legs,
        window_turn_legs,
        token_limits_legs,
        token_custody: Arc::clone(&token_custody),
        database_reads: Arc::clone(&reads),
        database_writer: writer,
        usage,
        live_turns: Arc::clone(&live_turns),
        accounts_in_flight: Arc::clone(&accounts_in_flight),
        home_lock: Arc::clone(&home_lock),
        scheduler,
        wall_clock: clock,
        wake_helper: wake_helper.clone(),
        publisher: Arc::clone(&publisher) as _,
        request_held,
        daemon_started_at,
    }));
    let sign_in = Arc::new(ProviderSignInBroker::new(
        Arc::clone(&registry),
        sign_in_legs,
        account_legs.clone(),
        Arc::clone(&publisher) as _,
        Arc::clone(&observer) as Arc<dyn SignedInAccountWatcher>,
        Arc::clone(&home_lock),
        Arc::clone(&accounts_in_flight),
    ));
    let sweep = sign_in
        .begin_account_change()
        .expect("the new sign-in broker has not been shared or stopped");
    let minted_home_sweep = start_minted_home_sweep(
        &registry,
        &account_legs,
        data_folder.to_path_buf(),
        ACCOUNT_SIGN_OUT_BOUND,
        sweep,
    )
    .await;
    // Reconcile any interrupted replacement before touching registered profiles.
    remove_sign_in_move_leftovers(&account_legs, &registry).await;
    let home_setup = tokio::spawn(set_up_account_homes(
        Arc::clone(&registry),
        home_setup_legs,
        project_changes,
    ));
    let account_switch = Arc::new(AccountSwitch::new(AccountSwitchDeps {
        accounts: Arc::clone(&registry),
        publisher: Arc::clone(&publisher),
        accounts_in_flight: Arc::clone(&accounts_in_flight),
        account_reader: Arc::clone(&reader),
        switch_legs,
        level_moves: Arc::clone(&provider_sessions) as _,
        appender,
        reads: Arc::clone(&reads),
        read_damaged_from_sequence,
        observer: Arc::clone(&observer),
    }));
    // Each session's start waits on the switch's hold, and a failed resume asks its follow again.
    let starts: Arc<dyn SessionAccountStarts> = Arc::new(SwitchAccountStarts::new(
        &account_switch,
        machine_device_id.clone(),
    ));
    provider_sessions
        .register_account_starts(Arc::clone(&starts))
        .expect("the provider sessions take their account switch here alone");
    let account_move_record = Arc::new(SessionAccountMoveRecord::new(
        &account_switch,
        machine_device_id.clone(),
    ));
    ProviderAccountPlane {
        starts,
        update_maintenance: account_maintenance(
            Arc::clone(&observer),
            Arc::clone(&sign_in),
            wake_helper.clone(),
        ),
        wake_helper,
        methods: ProviderAccountMethodSources {
            accounts: Arc::clone(&registry),
            providers,
            sign_in: Arc::clone(&sign_in),
            accounts_in_flight,
            token_custody,
            observer: Arc::clone(&observer),
            account_legs: account_legs.clone(),
            spawner,
            memory_import_legs,
            home_lock: Arc::clone(&home_lock),
            live_turns,
            publisher: Arc::clone(&publisher),
            database_reads: Arc::clone(&reads),
            machine_device_id: machine_device_id.clone(),
            account_switch: Arc::clone(&account_switch),
        },
        reader,
        registry: Arc::clone(&registry),
        account_move_record,
        home_lock,
        observation: ProviderAccountObservation {
            observer,
            usage_events: None,
            sign_in,
            account_switch,
            machine_device_id,
            reads,
            publisher,
            minted_home_sweep: Some(minted_home_sweep),
            home_setup,
            signed_in_follow: None,
            accounts: registry,
            account_legs,
            kept_joins: None,
            pending_removals,
        },
    }
}

/// Reads the homes a stop left minted for new accounts before any sign-in can mint another, then
/// signs out and removes on a task of its own those no row took, each sign-out within `bound`, so
/// the start never waits on a provider's sign-out. Answers that task.
pub(super) async fn start_minted_home_sweep(
    registry: &ProviderAccountRegistry,
    account_legs: &HashMap<ProviderId, Arc<dyn ProviderAccountLegs>>,
    data_folder: PathBuf,
    bound: Duration,
    sweep: TaskTrackerToken,
) -> JoinHandle<()> {
    let leftovers = LeftoverMintedHomes::read(registry, data_folder).await;
    let account_legs = account_legs.clone();
    tokio::spawn(async move {
        let _sweep = sweep;
        leftovers.remove_unadmitted(&account_legs, bound).await;
    })
}

/// Asks each driver in `providers` for its account legs and for each act they offer.
pub(super) fn collect_provider_account_legs(providers: &ProviderRegistry) -> ProviderAccountLegSet {
    let mut legs_set = ProviderAccountLegSet::default();
    for (provider, driver) in providers.drivers() {
        let legs = driver.account_legs();
        if let Some(observe) = Arc::clone(&legs).observe_legs() {
            legs_set.observe.insert(provider.clone(), observe);
        }
        if let Some(memory_import) = Arc::clone(&legs).memory_import_legs() {
            legs_set
                .memory_import
                .insert(provider.clone(), memory_import);
        }
        if let Some(switch) = Arc::clone(&legs).switch_legs() {
            legs_set.switch.insert(provider.clone(), switch);
        }
        if let Some(window_turn) = Arc::clone(&legs).window_turn_legs() {
            legs_set.window_turn.insert(provider.clone(), window_turn);
        }
        if let Some(token_limits) = Arc::clone(&legs).token_limits_legs() {
            legs_set.token_limits.insert(provider.clone(), token_limits);
        }
        if let Some(sign_in) = Arc::clone(&legs).sign_in_legs() {
            legs_set.sign_in.insert(provider.clone(), sign_in);
        }
        if let Some(token_status) = Arc::clone(&legs).token_status_legs() {
            legs_set.token_status.insert(provider.clone(), token_status);
        }
        if let Some(home_setup) = Arc::clone(&legs).home_setup_legs() {
            legs_set.home_setup.insert(provider.clone(), home_setup);
        }
        legs_set.account.insert(provider.clone(), legs);
    }
    legs_set
}

impl ProviderAccountObservation {
    /// Begins beside the start the join of each lasting provider process a stop left running,
    /// then moves each session a stop left on another account than its provider's current one onto
    /// it, then follows each current account the notices show able to run, schedules every
    /// registered account's reads and window starts, has each turn metered on an account end that
    /// account's turn and each run's end ask the turn-end reads a live turn turned away, and
    /// publishes each quota reading a turn pushed as the window projection keeps it, the observer
    /// publishing what its own reads keep. Fails when those sessions or the accounts cannot be
    /// read or the scheduler has stopped. Runs inside the daemon's runtime, which each turn's end
    /// and each reading is read on.
    pub(crate) async fn start(
        &mut self,
        followers: &Arc<SessionEventFollowers>,
    ) -> Result<(), DaemonStartError> {
        let (account_legs, accounts) = (self.account_legs.clone(), Arc::clone(&self.accounts));
        let pending = self.pending_removals.take();
        let sign_in = Arc::clone(&self.sign_in);
        self.kept_joins = Some(tokio::spawn(async move {
            join_kept_services(&account_legs, &accounts).await;
            let Some(pending) = pending else {
                return;
            };
            let Ok(_change) = sign_in.begin_account_change() else {
                // Erase or shutdown owns the remaining inventory.
                return;
            };
            if let Err(error) = pending
                .failure
                .retry_marked(&pending.tokens, &pending.providers)
                .await
            {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "an account removal remains marked for the next start"
                );
            }
        }));
        // Before the start admits the runs the stop left waiting, so none begins on the old
        // account.
        self.account_switch
            .follow_current_accounts(&self.machine_device_id)
            .await
            .map_err(DaemonStartError::AccountFollow)?;
        let notices = self.account_notices();
        self.signed_in_follow = Some(tokio::spawn(
            Arc::clone(&self.account_switch)
                .follow_accounts_able_to_run(notices, self.machine_device_id.clone()),
        ));
        self.observer.start().await?;
        let observer = Arc::clone(&self.observer);
        let reads = Arc::clone(&self.reads);
        let publisher: Arc<dyn ProviderAccountNotificationPublisher> =
            Arc::clone(&self.publisher) as _;
        let runtime = Handle::current();
        // The binding cursors' follow, attached before this one, has recorded an ended run by the
        // time this hears it, so the run's turn no longer reads as live.
        self.usage_events = Some(followers.follow_all(move |event| {
            Ok(follow_usage_event(
                &*observer, &reads, &publisher, event, &runtime,
            )?)
        }));
        Ok(())
    }

    /// Cancels every sign-in under way and waits up to `bound` for each to settle, a new
    /// account's minted home signed out, where its provider ran there, and removed, answering
    /// whether all did.
    pub(crate) async fn end_sign_ins(&self, bound: Duration) -> bool {
        self.sign_in.stop(bound).await
    }

    /// Waits up to `bound` for the start's sweep of the homes a stop left minted for new accounts,
    /// ending it then; a home it did not reach stays marked for the next start. Answers the sweep
    /// when it ended abnormally or ran past the bound.
    pub(crate) async fn end_minted_home_sweep(
        &mut self,
        bound: Duration,
    ) -> Vec<DaemonStopFailure> {
        end_start_tasks(
            self.minted_home_sweep
                .take()
                .map(|sweep| (MINTED_HOME_SWEEP_TASK, sweep)),
            bound,
        )
        .await
    }

    /// A subscription to the account notices, reading every one published from this call on.
    pub(crate) fn account_notices(&self) -> broadcast::Receiver<AccountUpdate> {
        self.publisher.subscribe()
    }

    /// Ends the follows, the start's setup of the homes, the join of the processes a stop left and
    /// every account's job, timer and the wake watch; a read under way finishes, and so does a move
    /// the follow of an account able to run began.
    pub(crate) fn stop(&mut self) {
        self.usage_events = None;
        if let Some(follow) = self.signed_in_follow.take() {
            follow.abort();
        }
        self.home_setup.abort();
        // A start the join asked for runs on its service's own supervisor, which the stop ends.
        if let Some(joins) = self.kept_joins.take() {
            joins.abort();
        }
        self.observer.stop();
    }
}

/// The follow of each committed `event` once the observer has started, run on the writer's pump,
/// so it only reads the event and hands it on inside `runtime`: a metered turn's end or a run's
/// end to `observer`, and a quota reading a turn pushed to `publisher` as the window projection
/// over `reads` keeps it. Fails as the event's payload does not read.
pub(super) fn follow_usage_event(
    observer: &dyn AccountTurnObserver,
    reads: &Arc<DatabaseReadPool>,
    publisher: &Arc<dyn ProviderAccountNotificationPublisher>,
    event: &CommittedEvent,
    runtime: &Handle,
) -> Result<(), serde_json::Error> {
    if hand_turn_end(observer, event, runtime)? {
        return Ok(());
    }
    if event.envelope.event_type() == SessionEventType::UsageRateLimitUpdated {
        let updated = UsageRateLimitUpdatedPayload::deserialize(event.envelope.payload())?;
        // A limits read's whole set goes out from the observer once the read's time is on the
        // account's row; only what a turn pushed goes out from here.
        if updated.whole_set.is_some() {
            return Ok(());
        }
        let (reads, publisher) = (Arc::clone(reads), Arc::clone(publisher));
        runtime.spawn(async move {
            if let Err(error) = publish_usage_window(&reads, &*publisher, &updated).await {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "a quota reading was not published; the next list reads it"
                );
            }
        });
    }
    Ok(())
}

/// Publishes the window `updated` names as the window projection now keeps it, the newest reading
/// of that account, limit and length, or label where it has no length; nothing where the
/// projection keeps none, as for a reading it takes no row for. Fails when the stored readings
/// cannot be read.
pub(super) async fn publish_usage_window(
    reads: &DatabaseReadPool,
    publisher: &dyn ProviderAccountNotificationPublisher,
    updated: &UsageRateLimitUpdatedPayload,
) -> Result<(), ProviderAccountRegistryError> {
    let limit_id = updated
        .limit_id
        .as_ref()
        .map_or(PROVIDER_QUOTA_DEFAULT_LIMIT_ID, |limit_id| {
            limit_id.as_str()
        });
    let window = read_usage_windows(reads, Some(updated.provider.clone()))
        .await?
        .into_iter()
        .find(|window| {
            window.account_id == updated.provider_account_id
                && window.limit_id.as_str() == limit_id
                && window
                    .window_mins
                    .map(|window_mins| window_mins.get().cast_signed())
                    == updated.window_mins.map(SafeSignedInt::get)
                && window.label == updated.label
        });
    if let Some(window) = window {
        publisher.publish(ProviderAccountNotification::UsageWindowUpdated {
            account_id: window.account_id.clone(),
            window,
        });
    }
    Ok(())
}

// Hands `observer`, inside `runtime`, the turn `event` metered as ended on its account, or the
// run whose terminal state it records as closed; answers whether `event` was either. Fails as a
// metered turn's payload does not read.
fn hand_turn_end(
    observer: &dyn AccountTurnObserver,
    event: &CommittedEvent,
    runtime: &Handle,
) -> Result<bool, serde_json::Error> {
    let event_type = event.envelope.event_type();
    if event_type == SessionEventType::UsageTokenCountRecorded {
        let recorded = UsageTokenCountRecordedPayload::deserialize(event.envelope.payload())?;
        let _runtime = runtime.enter();
        observer.turn_ended(recorded.provider_account_id);
        return Ok(true);
    }
    if RunStateEventType::try_from(event_type)
        .is_ok_and(|run_state| run_state.state().is_terminal())
    {
        let _runtime = runtime.enter();
        observer.turn_closed();
        return Ok(true);
    }
    Ok(false)
}

// One pass at startup and another after each change to the attached roots. A launch also
// applies the current roots before it starts, so a new home or a failed pass cannot miss them.
async fn set_up_account_homes(
    registry: Arc<ProviderAccountRegistry>,
    home_setup_legs: HashMap<ProviderId, Arc<dyn ProviderHomeSetupLegs>>,
    mut project_changes: watch::Receiver<()>,
) {
    let mut is_start = true;
    loop {
        for (provider, legs) in &home_setup_legs {
            let accounts = match registry.list(Some(provider.clone())).await {
                Ok(accounts) => accounts,
                Err(error) => {
                    tracing::warn!(
                        provider = provider.as_str(),
                        error = &error as &(dyn std::error::Error + 'static),
                        "the accounts could not be listed for home setup"
                    );
                    continue;
                }
            };
            for account in accounts {
                if is_start && let Err(error) = legs.set_up_home(&account).await {
                    tracing::warn!(
                        provider = provider.as_str(),
                        error = &error as &(dyn std::error::Error + 'static),
                        "an account's home could not be set up at startup"
                    );
                }
                if let Err(error) = legs.sync_project_trust(&account).await {
                    tracing::warn!(
                        provider = provider.as_str(),
                        error = &error as &(dyn std::error::Error + 'static),
                        "project trust could not be updated in an account's home"
                    );
                }
            }
        }
        if project_changes.changed().await.is_err() {
            return;
        }
        is_start = false;
    }
}

// Joins each lasting process each provider's stop left running, logging each home not joined and
// each provider whose pass could not run; the next start joins what this one did not.
async fn join_kept_services(
    account_legs: &HashMap<ProviderId, Arc<dyn ProviderAccountLegs>>,
    registry: &ProviderAccountRegistry,
) {
    for (provider, legs) in account_legs {
        match legs.join_kept_services(registry).await {
            Ok(unjoined) => {
                for failure in unjoined {
                    tracing::warn!(
                        provider = provider.as_str(),
                        error = &failure as &(dyn std::error::Error + 'static),
                        "a provider process a stop left running was not joined"
                    );
                }
            }
            Err(error) => tracing::warn!(
                provider = provider.as_str(),
                error = &error as &(dyn std::error::Error + 'static),
                "the provider processes a stop left running were not joined"
            ),
        }
    }
}

// Removes what each provider's stopped sign-in move left beside its accounts, logging each
// leftover not removed and each provider whose sweep could not run; the next start sweeps again.
async fn remove_sign_in_move_leftovers(
    account_legs: &HashMap<ProviderId, Arc<dyn ProviderAccountLegs>>,
    registry: &ProviderAccountRegistry,
) {
    for (provider, legs) in account_legs {
        match legs.remove_sign_in_move_leftovers(registry).await {
            Ok(unremoved) => {
                for failure in unremoved {
                    tracing::warn!(
                        provider = provider.as_str(),
                        error = &failure as &(dyn std::error::Error + 'static),
                        "a stopped sign-in move's leftover stays until the next start sweeps it"
                    );
                }
            }
            Err(error) => tracing::warn!(
                provider = provider.as_str(),
                error = &error as &(dyn std::error::Error + 'static),
                "a stopped sign-in move's leftovers were not swept; the next start sweeps them"
            ),
        }
    }
}
