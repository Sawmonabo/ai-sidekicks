//! Starts queued runs and continues interrupted ones after the memory and setup gates.
//! Compaction and undo hold the lead until its opening can be chosen. A newer provider turn
//! takes precedence, and an interrupt keeps the person's choice for waiting messages.
//! A failed hand-over returns its unsent opening to the draft. A replacement keeps the
//! reservation and waits for a place on its own provider.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::orchestration::OrchestrationRunConfig;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{
    MessageContent, QueueItemDeliveryFailureCause, QueueItemNotDeliveredReason, read_message_words,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::ProviderAccountReader;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::process_identity::ProviderProcessIds;
use sidekicks_session::queue_store::{
    QueueItemBody, QueueItemOutcome, QueueItemReader, QueueItemRecord, RecordedQueueItemState,
    session_takes_messages,
};
use sidekicks_session::run::engine::RunEngine;
use sidekicks_session::run::engine::errors::RunEngineError;
use sidekicks_session::run::read::read_turn_taken_through;
use sidekicks_session::run::refusals::RunRefusal;
use sidekicks_session::run::start_request::{DaemonStopRefusal, RunStartRequest};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::{PortRegistration, PortRegistrationError};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use tokio::sync::watch;
use tokio_util::task::TaskTracker;
use tracing::Instrument as _;

use self::compactions::{CompactionsRun, QueuedCompactions};
use self::gate::{LeadAdmission, Placed};
use self::opening::{DriverOpening, OpeningItem};
use self::queued_run_end::opening_delivery;
use self::refused_turn_cut::RefusedTurnCuts;
use self::run_changes::SessionRunChanges;
use crate::agent_switch::AgentSwitchBoundary;
use crate::changes::QueueChangeSignals;
use crate::delivery::QueueDelivery;
use crate::error::QueueError;
use crate::memory_gate::{MemoryAdmission, MemoryAdmissionState, MemoryGate};
use crate::provider_session::ProviderSessions;
use crate::read;
use crate::recorder::QueueRecorder;
use crate::run_token_limit::RunTokenLimitReader;
use crate::session_lock::QueueSessionLock;

pub(crate) mod agent;
pub(crate) mod compactions;
mod continues;
mod delegation;
mod gate;
pub(crate) mod next_lead_run;
mod opening;
mod queued_run_end;
pub(crate) mod refused_turn_cut;
mod run_changes;
mod skill_picks;
pub mod spend_hold;
pub(crate) mod start;
mod workflow;

pub(crate) use self::agent::Dispatch;
pub(crate) use self::opening::RunOpenings;

/// How long a queued run waits for the memory gate before its messages are not delivered, and
/// then for its session's process to settle: past five minutes a run is not starting soon, and the
/// person is better told so.
pub(crate) const QUEUE_DELIVERY_TIMEOUT: Duration = Duration::from_mins(5);

// The detail of a run that waited past the delivery timeout.
static TIMED_OUT_DETAIL: LazyLock<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>> =
    LazyLock::new(|| {
        FreeFormText::new("The run waited longer than the delivery timeout to start".to_owned())
            .expect("the detail is non-blank and within the cap")
    });

/// What the admission reads, writes and calls.
pub(crate) struct QueueAdmissionDeps {
    /// The read pool every queue and run read goes through.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// Records each opening's outcome.
    pub(crate) recorder: Arc<QueueRecorder>,
    /// Starts, continues and ends runs.
    pub(crate) engine: Arc<RunEngine>,
    /// Opens each session's provider session and each run's binding.
    pub(crate) provider_sessions: Arc<ProviderSessions>,
    /// The drivers and their descriptors.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// Reads each provider's current account, which a new run follows when its session is bound
    /// to none.
    pub(crate) provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    /// Reads the token limit a new lead run is admitted with.
    pub(crate) token_limits: Arc<PortRegistration<Arc<dyn RunTokenLimitReader>>>,
    /// The gate every start waits its turn at.
    pub(crate) memory_gate: Arc<MemoryGate>,
    /// The identity of each session's provider process.
    pub(crate) processes: Arc<dyn ProviderProcessIds>,
    /// The queue's own per-session lock.
    pub(crate) session_lock: Arc<QueueSessionLock>,
    /// Where each damaged session's log stops being readable.
    pub(crate) read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// The openings of the runs whose drivers are being started.
    pub(crate) openings: Arc<RunOpenings>,
    /// Hands the messages a newer lead run took over from a continue given up, and keeps the
    /// undos' and compactions' holds on each session's lead.
    pub(crate) delivery: QueueDelivery,
    /// Runs the compactions first among a run's waiting items before its opening is read.
    pub(crate) compactions: Arc<dyn QueuedCompactions>,
    /// Cuts a turn too long for the context window the provider still holds before a lead turn.
    pub(crate) refused_turn_cuts: Arc<dyn RefusedTurnCuts>,
    /// The queues' change signals, which a run whose held compaction waits follows.
    pub(crate) signals: Arc<QueueChangeSignals>,
    /// How long a run waits at the gate, unless a held compaction is first among its lead items,
    /// and then for its session's process to settle.
    pub(crate) delivery_timeout: Duration,
}

// What the admission holds per run.
#[derive(Default)]
struct AdmissionState {
    // Each run's place at the gate, from its queuing until it ends.
    places: HashMap<RunId, Arc<MemoryAdmission>>,
    // Each start or continue in flight, which reads `true` once it has written its opening's
    // outcome.
    starts: HashMap<RunId, watch::Receiver<bool>>,
    // Runs released while their start still read what it weighs at the gate; they never enqueue.
    released_before_enqueue: HashSet<RunId>,
    // Runs whose own start brought up the provider process the gate learns their peak from.
    process_starting: HashSet<RunId>,
    // A child starts its own process. Its peak must never come from the session lead.
    child_processes: HashMap<RunId, (AgentId, Arc<dyn ProviderDriver>)>,
    // Each open bridge retains at most its newest binding, independently of gate reservations.
    bridges: HashMap<(SessionId, AgentId), Option<agent::BridgeBinding>>,
    // Workflow turns report their state to the step that owns the run.
    workflows: HashMap<RunId, std::sync::Weak<workflow::WorkflowTurn>>,
}

impl AdmissionState {
    fn starting_place(&self, run_id: RunId) -> Option<Arc<MemoryAdmission>> {
        self.places
            .get(&run_id)
            .filter(|place| {
                self.process_starting.contains(&run_id)
                    && place.state() != MemoryAdmissionState::Waiting
            })
            .cloned()
    }

    fn leave_gate(&mut self, run_id: RunId) -> bool {
        self.process_starting.remove(&run_id);
        self.child_processes.remove(&run_id);
        self.places.remove(&run_id).is_some()
    }
}

/// Starts the runs sends queue and holds each one's place at the memory gate until it ends. A
/// start's failure is written to the run and its messages, and to the service log.
pub struct QueueAdmission {
    /// Live authorizations for app-authored quota continuations.
    pub(crate) quota: crate::service::quota::QuotaWaits,
    deps: QueueAdmissionDeps,
    switches: PortRegistration<Arc<dyn AgentSwitchBoundary>>,
    spend: PortRegistration<Arc<dyn spend_hold::SpendHold>>,
    state: Mutex<AdmissionState>,
    native_starts: delegation::NativeStarts,
    tasks: TaskTracker,
    // Each session's run and process changes, which a held compaction refused for now waits on.
    run_changes: SessionRunChanges,
    spend_changes: SessionRunChanges,
    // Reads `true` once the daemon stops, which ends every wait with no limit of its own.
    stopping: watch::Sender<bool>,
    /// Holds a start or continue before it takes the session's lock to read its opening.
    #[cfg(test)]
    pub(crate) head_read_pause: sidekicks_std::pause_point::PausePoint,
}

impl QueueAdmission {
    /// An admission over `deps`, holding no place.
    pub(crate) fn new(deps: QueueAdmissionDeps) -> Self {
        Self {
            deps,
            quota: crate::service::quota::QuotaWaits::default(),
            switches: PortRegistration::new("agent switches"),
            spend: PortRegistration::new("session spend"),
            state: Mutex::new(AdmissionState::default()),
            native_starts: Arc::default(),
            tasks: TaskTracker::new(),
            run_changes: SessionRunChanges::default(),
            spend_changes: SessionRunChanges::default(),
            stopping: watch::Sender::new(false),
            #[cfg(test)]
            head_read_pause: sidekicks_std::pause_point::PausePoint::default(),
        }
    }

    /// Registers the agent switch settlement once. A second registration fails.
    pub fn register_switches(
        &self,
        switches: Arc<dyn AgentSwitchBoundary>,
    ) -> Result<(), PortRegistrationError> {
        self.switches.register(switches)
    }

    /// Starts the queued run `run_id` on a task of its own, once the memory gate admits it. A start
    /// of the run already under way is left to finish, and none begins while an undo or a
    /// compaction holds the session's lead: the hold's release starts the run.
    pub(crate) fn start(self: &Arc<Self>, session_id: SessionId, run_id: RunId) {
        if self.deps.delivery.is_lead_held(session_id) {
            return;
        }
        let Some(done) = self.begin(run_id) else {
            return;
        };
        let admission = Arc::clone(self);
        self.tasks.spawn(
            async move {
                if let Err(error) = admission.start_queued(session_id, run_id).await {
                    admission
                        .settle_failed_start(session_id, run_id, error)
                        .await;
                }
                admission.finish(run_id, &done);
            }
            .instrument(tracing::Span::current()),
        );
    }

    /// Continues the interrupted run `run_id` on a task of its own, the first lead message waiting
    /// for it opening its next turn and the rest handed once it runs: its parked place taken
    /// again, else a new place it waits for as a start does. A wait past the delivery timeout
    /// leaves the run interrupted with its messages not delivered; a continue that fails while the
    /// run still reads interrupted leaves those still waiting not delivered too; one a newer lead
    /// run took them over from is let go quietly. A start or continue already under way is left.
    pub(crate) fn continue_run(
        self: &Arc<Self>,
        session_id: SessionId,
        run_id: RunId,
        version: i64,
    ) {
        let Some(done) = self.begin(run_id) else {
            return;
        };
        let admission = Arc::clone(self);
        self.tasks.spawn(
            async move {
                let result = admission
                    .continue_interrupted(session_id, run_id, version)
                    .await;
                if let Err(error) = result {
                    admission
                        .settle_failed_continue(session_id, run_id, version, error)
                        .await;
                }
                admission.finish(run_id, &done);
            }
            .instrument(tracing::Span::current()),
        );
    }

    /// Settles once the start or continue of `run_id` has written its opening's outcome; at once
    /// when none runs.
    pub(crate) async fn settled(&self, run_id: RunId) {
        let start = self.lock().starts.get(&run_id).cloned();
        if let Some(mut start) = start {
            // A start dropped with the runtime has nothing left to wait for.
            drop(start.wait_for(|is_done| *is_done).await);
        }
    }

    /// Whether the queue holds `run_id`'s place at the gate or is starting it.
    pub(crate) fn is_admitting(&self, run_id: RunId) -> bool {
        let state = self.lock();
        state.places.contains_key(&run_id) || state.starts.contains_key(&run_id)
    }

    /// Whether a start or continue of `run_id` is under way.
    pub(crate) fn is_starting(&self, run_id: RunId) -> bool {
        self.lock().starts.contains_key(&run_id)
    }

    /// Gives up the run's reservation while it waits on a person; a run holding none is left.
    pub(crate) fn park(&self, run_id: RunId) {
        let place = self.lock().places.get(&run_id).cloned();
        if let Some(place) = place
            && place.state() == MemoryAdmissionState::Admitted
            && let Err(error) = place.park()
        {
            tracing::error!(
                run_id = %run_id,
                error = &error as &(dyn Error + 'static),
                "a run's place at the memory gate could not be parked"
            );
        }
    }

    /// Puts a parked run back in the gate's line, the run going on while it waits; a run not
    /// parked is left.
    pub(crate) fn resume(&self, run_id: RunId) {
        let place = self.lock().places.get(&run_id).cloned();
        if let Some(place) = place
            && place.state() == MemoryAdmissionState::Parked
            && let Err(error) = place.resume()
        {
            tracing::error!(
                run_id = %run_id,
                error = &error as &(dyn Error + 'static),
                "a run's place at the memory gate could not rejoin the line"
            );
        }
    }

    /// Keeps the place of `run_id`, which ended interrupted, parked while its provider process
    /// lives, so a continue takes it again until [`QueueAdmission::release`]; with no process, or
    /// none granted, it is released.
    pub(crate) fn park_interrupted(&self, session_id: SessionId, run_id: RunId) {
        self.park(run_id);
        let is_parked = self
            .lock()
            .places
            .get(&run_id)
            .is_some_and(|place| place.state() == MemoryAdmissionState::Parked);
        if !is_parked || self.deps.processes.process_identity(&session_id).is_none() {
            self.release(run_id);
        }
    }

    /// Reads the peak of the session's provider process into the run's place at the gate, when the
    /// run's own start brought that process up. Fails when the read does.
    pub(crate) async fn observe_process_peak(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<(), QueueError> {
        let (place, child) = {
            let state = self.lock();
            // Workflow steps read their own peak, including in the guest on WSL.
            if state.workflows.contains_key(&run_id) {
                return Ok(());
            }
            let Some(place) = state.starting_place(run_id) else {
                return Ok(());
            };
            (place, state.child_processes.get(&run_id).cloned())
        };
        let process_id = match child {
            Some((agent, driver)) => driver.agent_process_id(agent),
            None => self
                .deps
                .processes
                .process_identity(&session_id)
                .map(|id| id.process_id),
        };
        if let Some(process_id) = process_id {
            place.observe_process_peak(process_id).await?;
        }
        Ok(())
    }

    /// Ends the run's place at the gate: a run still waiting leaves the line and is never started.
    pub(crate) fn release(&self, run_id: RunId) {
        let mut state = self.lock();
        if !state.leave_gate(run_id) && state.starts.contains_key(&run_id) {
            state.released_before_enqueue.insert(run_id);
        }
    }

    /// Write any admission still owed when the run ends, under the session lock.
    /// A read or write failure keeps the opening for the next settlement.
    pub(crate) async fn settle_opening(&self, run_id: RunId) -> Result<(), QueueError> {
        let Some(opening) = self.deps.openings.get(run_id) else {
            return Ok(());
        };
        if read::item::<QueueError>(&self.deps.pool, opening.id)
            .await?
            .as_ref()
            .is_some_and(is_waiting)
        {
            self.record_admitted(&opening, run_id).await?;
        }
        self.deps.openings.remove(run_id);
        Ok(())
    }

    /// Marks the admission stopping, so [`QueueAdmission::wait`] answers once no start or
    /// continue runs; one started after still counts. A start or continue waiting with no limit,
    /// for a held compaction, gives up its wait and leaves its run as it was.
    pub(crate) fn close(&self) {
        self.stopping.send_replace(true);
        self.tasks.close();
    }

    /// Tells what waits on `session_id`'s runs that one of them, or its provider process, changed.
    pub fn note_run_change(&self, session_id: SessionId) {
        self.run_changes.raise(session_id);
    }

    /// Tells what waits on `session_id`'s runs that the session closed.
    pub(crate) fn note_session_closed(&self, session_id: SessionId) {
        self.run_changes.close(session_id);
        self.spend_changes.close(session_id);
    }

    /// Waits, once closed, for every start and continue under way.
    pub(crate) async fn wait(&self) {
        self.tasks.wait().await;
    }

    /// Whether no start or continue runs.
    pub(crate) fn is_idle(&self) -> bool {
        self.tasks.is_empty()
    }

    // Marks a start or continue of `run_id` under way, answering its done signal, or `None` when
    // one already is.
    fn begin(&self, run_id: RunId) -> Option<watch::Sender<bool>> {
        let mut state = self.lock();
        if state.starts.contains_key(&run_id) {
            return None;
        }
        let (done, start) = watch::channel(false);
        state.starts.insert(run_id, start);
        Some(done)
    }

    fn finish(&self, run_id: RunId, done: &watch::Sender<bool>) {
        let mut state = self.lock();
        state.starts.remove(&run_id);
        state.released_before_enqueue.remove(&run_id);
        done.send_replace(true);
    }

    // Under the queue hold, leave a displaced helper's words on its own queue for retry.
    async fn accepts_opening(
        &self,
        run_id: RunId,
        item: &QueueItemRecord,
        driver: &dyn ProviderDriver,
        cause: QueueItemDeliveryFailureCause,
    ) -> Result<bool, QueueError> {
        if let Err(error) = crate::delivery::check_followup(&self.deps.providers, item, driver) {
            self.deps.openings.remove(run_id);
            self.record_failed_opening(item, &error, cause).await?;
            return Ok(false);
        }
        Ok(true)
    }

    async fn start_queued(
        self: &Arc<Self>,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<(), QueueError> {
        let mut spend = self.watch_spend(session_id);
        if !self.wait_for_lead(session_id, run_id, &mut spend).await? {
            return Ok(());
        }
        let mut has_ended_item = false;
        let mut pending = self.pending_reservation(run_id);
        loop {
            if read_turn_taken_through::<QueueError>(&self.deps.pool, run_id).await? {
                let hold = self.deps.session_lock.hold_session(session_id).await;
                return self.yield_queued_run(&hold, run_id).await;
            }
            let (binding, initial) = match self.settle_before_run(session_id, run_id).await {
                Err(error @ QueueError::Switch(_))
                    if !DaemonStopRefusal::is_among_causes(&error) =>
                {
                    return self
                        .fail_admission(session_id, run_id, pending, None, Some(error))
                        .await;
                }
                result => result?,
            };
            let provider = binding.target.lead.binding.provider_name.clone();
            let placement = self
                .admit_lead(
                    session_id,
                    run_id,
                    &binding.target,
                    initial.goal.is_some(),
                    &mut spend,
                )
                .await;
            let (driver, execution_posture) = match placement {
                Ok(LeadAdmission::Ready(driver, posture)) => (driver, posture),
                Ok(LeadAdmission::Released) => return Ok(()),
                Err(error) if DaemonStopRefusal::is_among_causes(&error) => return Err(error),
                failure @ (Err(_) | Ok(LeadAdmission::TimedOut)) => {
                    let _switch = if let Some(hand_over) = &binding.hand_over {
                        let Some(hold) = hand_over
                            .hold_if_pending(
                                binding.target.lead.agent_id,
                                self.switches.require_port()?.as_ref(),
                                &self.deps.pool,
                            )
                            .await?
                        else {
                            // Keep the reservation for the replacement, even before gate entry.
                            self.lock().leave_gate(run_id);
                            continue;
                        };
                        Some(hold)
                    } else {
                        None
                    };
                    return self
                        .fail_admission(
                            session_id,
                            run_id,
                            pending,
                            binding.hand_over.as_deref(),
                            failure.err(),
                        )
                        .await;
                }
            };
            let start_failed = QueueItemDeliveryFailureCause::StartFailed;
            let (mut opening, mut driver_opening) = loop {
                match self.run_first_compactions(session_id, run_id, None).await? {
                    CompactionsRun::Ran { has_ended } => has_ended_item |= has_ended,
                    // The run stays queued for the daemon's next start.
                    CompactionsRun::Stopped => return Ok(()),
                }
                if !self.wait_for_lead(session_id, run_id, &mut spend).await? {
                    return Ok(());
                }
                let hold = self.hold_session_for_opening(session_id, run_id).await?;
                if read_turn_taken_through::<QueueError>(&self.deps.pool, run_id).await? {
                    return self.yield_queued_run(&hold, run_id).await;
                }
                let is_placed = self.lock().places.contains_key(&run_id);
                let mut candidates = if is_placed {
                    self.read_waiting(run_id).await?
                } else {
                    Vec::new()
                };
                // An archive can commit while its withdrawal still waits for the plan lock.
                // Leave that seed for the withdrawal, even if this start got the queue lock first.
                if candidates.iter().any(|item| item.body.is_hand_off_seed())
                    && !self
                        .deps
                        .pool
                        .read(ReadLength::Short, move |reader| {
                            Ok::<_, QueueError>(session_takes_messages(reader, &session_id)?)
                        })
                        .await?
                {
                    candidates.retain(|item| !item.body.is_hand_off_seed());
                }
                match self.take_opening(pending, &candidates) {
                    // Handed behind a compaction, it starts a turn of the provider's own, whose run
                    // takes it, so the run gives way once that run holds the session's turn.
                    Some(opening) if self.deps.delivery.is_handed(&opening.id) => {
                        self.deps.openings.remove(run_id);
                        drop(hold);
                        if !self
                            .wait_out_handed_opening(session_id, run_id, opening.id)
                            .await?
                        {
                            return Ok(());
                        }
                        pending = self.pending_reservation(run_id);
                    }
                    Some(opening) => {
                        if opening.body.is_quota_continuation()
                            && (binding.hand_over.is_some()
                                || !self.quota.pending(session_id, opening.id))
                        {
                            self.deps.openings.remove(run_id);
                            self.deps
                                .recorder
                                .record_outcome(
                                    &opening,
                                    QueueItemOutcome::Canceled,
                                    &WireInstant::now(),
                                )
                                .await?;
                            has_ended_item = true;
                            pending = self.pending_reservation(run_id);
                            continue;
                        }
                        if binding.hand_over.is_none()
                            && !self
                                .accepts_opening(run_id, &opening, driver.as_ref(), start_failed)
                                .await?
                        {
                            has_ended_item = true;
                            pending = self.pending_reservation(run_id);
                            continue;
                        }
                        if let Some((source, prompt)) = &initial.prompt
                            && *source == provider
                            && binding.hand_over.is_none()
                            && opening.child_handle.is_none()
                            && opening.person_message().is_some()
                        {
                            self.deps.delivery.keep_after_prompt(run_id, &candidates);
                            break (
                                Some(opening),
                                DriverOpening::for_initial_prompt(prompt.clone()),
                            );
                        }
                        if binding.hand_over.is_some()
                            && matches!(opening.body, QueueItemBody::Review { .. })
                        {
                            // Reviews use a separate provider request. Leave it queued behind the
                            // daemon's brief, so the review still runs as the provider's own next turn.
                            self.deps.openings.remove(run_id);
                            break (None, DriverOpening::for_brief());
                        }
                        if let Some(driver_opening) = DriverOpening::of(&opening) {
                            break (Some(opening), driver_opening);
                        }
                        // A compaction that came first meanwhile runs before the run opens.
                        self.deps.openings.remove(run_id);
                        pending = self.pending_reservation(run_id);
                    }
                    // Compactions and refused follow-ups can leave a run with nothing to open.
                    None if has_ended_item && is_placed => {
                        return self
                            .stop_emptied_run(&hold, run_id, Vec::new(), Vec::new())
                            .await;
                    }
                    None => return Ok(()),
                }
            };
            let switch_hold = if let Some(hand_over) = &binding.hand_over {
                let hold = hand_over
                    .hold_if_pending(
                        binding.target.lead.agent_id,
                        self.switches.require_port()?.as_ref(),
                        &self.deps.pool,
                    )
                    .await
                    .inspect_err(|_| {
                        self.deps.openings.remove(run_id);
                    })?;
                if hold.is_none() {
                    // Keep an undo's choice while the same run seeks a place for its new target.
                    let _queue = self.deps.session_lock.hold_session(session_id).await;
                    if let Some(item) = self.deps.openings.remove(run_id) {
                        self.reserve_opening(run_id, item.id);
                    }
                    self.lock().leave_gate(run_id);
                    pending = self.pending_reservation(run_id);
                    continue;
                }
                hold
            } else {
                None
            };
            // Only a confirmed move can displace a helper. Keep its reservation until then.
            if switch_hold.is_some()
                && let Some(item) = &opening
                && item
                    .body
                    .as_message()
                    .is_some_and(|message| message.followup.is_some())
            {
                let _queue = self.deps.session_lock.hold_session(session_id).await;
                if !self
                    .accepts_opening(run_id, item, driver.as_ref(), start_failed)
                    .await?
                {
                    (opening, driver_opening) = (None, DriverOpening::for_brief());
                }
            }
            let hand_over = binding.hand_over.clone();
            let follow = hand_over.as_ref().and_then(|_| {
                self.deps
                    .provider_sessions
                    .watch_hand_over(session_id, &binding.target.lead)
            });
            // The original item remains reserved through setup. Only its own
            // turn can spend its attachments, choices and delivery receipt.
            let dispatched = opening
                .as_ref()
                .filter(|_| !matches!(driver_opening.item, OpeningItem::InitialPrompt(_)));
            let mut receipt = None;
            let output_speed = driver_opening
                .output_speed_for_turn
                .clone()
                .or_else(|| binding.target.lead.binding.output_speed.clone());
            let started = self
                .deps
                .engine
                .start_run(RunStartRequest {
                    turn: self.turn_start(
                        session_id,
                        run_id,
                        &driver,
                        driver_opening,
                        execution_posture,
                        Some(Arc::new(binding)),
                    ),
                    opening_words: dispatched.and_then(|item| opening_words(&item.body)),
                    provider,
                    output_speed,
                    running_companions: dispatched.and_then(|item| {
                        opening_delivery(item, run_id, hand_over.is_some(), &mut receipt)
                    }),
                })
                .await;
            if let Err(start_error) = started {
                if let Some((item, receipt)) = opening.as_ref().zip(receipt) {
                    return self
                        .finish_failed_opening(item, run_id, receipt, start_error)
                        .await;
                }
                // A live interrupt decides an unstarted opening. A stop leaves it for recovery.
                self.deps.openings.remove(run_id);
                // A newer lead takes over this stopped run's waiting items.
                if let RunEngineError::Refused(RunRefusal::TurnTaken { .. }) = start_error {
                    return Ok(());
                }
                if DaemonStopRefusal::is_among_causes(&start_error) {
                    return Err(start_error.into());
                }
                let state = read::run_state(&self.deps.pool, run_id).await?;
                let is_unended = state == Some(RunState::Starting)
                    && matches!(start_error, RunEngineError::Several(_));
                if state != Some(RunState::Failed) && !is_unended {
                    return Err(start_error.into());
                }
                // A setup failure also settles a brief sent alone.
                let undelivered = hand_over.filter(|pending| !pending.was_delivered());
                if let Some(hand_over) = &undelivered {
                    hand_over.settle(false).await?;
                }
                if let Some(opening) = opening
                    && read::item::<QueueError>(&self.deps.pool, opening.id)
                        .await?
                        .as_ref()
                        .is_some_and(is_waiting)
                {
                    if undelivered.is_some() && !opening.body.is_hand_off_seed() {
                        self.deps
                            .recorder
                            .return_to_draft(std::slice::from_ref(&opening))
                            .await?;
                        self.deps.delivery.forget(&[opening.id]);
                    } else {
                        self.record_failed_opening(&opening, &start_error, start_failed)
                            .await?;
                    }
                }
                return Err(start_error.into());
            }
            drop(follow);
            drop(switch_hold);
            // A private first prompt leaves the goal for the queued opening.
            if let Some(goal) = initial.goal
                && (dispatched.is_some() || opening.is_none())
            {
                self.deps
                    .provider_sessions
                    .set_initial_goal(session_id, driver.as_ref(), goal)
                    .await;
            }
            if let Some(opening) = dispatched {
                if let Some(receipt) = receipt {
                    self.deps.recorder.raise_outcome(opening, &receipt);
                } else {
                    self.record_admitted(opening, run_id).await?;
                }
            }
            self.deps.openings.remove(run_id);
            return Ok(());
        }
    }

    // Waits until the session's process no longer comes back on its own, within the delivery
    // timeout; past it the start fails `provider.unavailable`, as it does for a process down, in
    // the daemon's own words alone.
    async fn settle_session(
        &self,
        session_id: SessionId,
        driver: &dyn ProviderDriver,
    ) -> Result<(), QueueError> {
        tokio::time::timeout(
            self.deps.delivery_timeout,
            driver.settle_session(session_id),
        )
        .await
        .map_err(|_elapsed| DriverError::from(session_process_unavailable(session_id)))??;
        Ok(())
    }

    // Every lead message waiting for the run reads not delivered, for `reason`. Called under
    // `_hold`.
    async fn mark_waiting_undelivered(
        &self,
        _hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        reason: QueueItemNotDeliveredReason,
    ) -> Result<(), QueueError> {
        for item in self.read_waiting(run_id).await? {
            self.record_not_delivered(&item, reason.clone()).await?;
        }
        Ok(())
    }

    /// The limits a new lead run of `session_id` is admitted with: the session's `Tokens per run`,
    /// else the daemon's, as it stands now, `None` with no limit set. Fails while no limits reader
    /// is registered, or as its read fails.
    pub(crate) async fn lead_run_config(
        &self,
        session_id: SessionId,
    ) -> Result<Option<OrchestrationRunConfig>, QueueError> {
        let token_limit = self
            .deps
            .token_limits
            .require_port()?
            .tokens_per_run(session_id)
            .await?;
        Ok(token_limit.map(|token_limit| OrchestrationRunConfig {
            token_limit: Some(token_limit),
        }))
    }

    /// Includes a workflow opening when checking if a queued run has any work left.
    pub(crate) async fn read_waiting(
        &self,
        run_id: RunId,
    ) -> Result<Vec<QueueItemRecord>, QueueError> {
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(QueueItemReader::new(reader).list_waiting_for_run(&run_id)?)
            })
            .await
    }

    // Holders neither await nor panic during an update, so poisoning leaves a whole state.
    fn lock(&self) -> MutexGuard<'_, AdmissionState> {
        lock(&self.state)
    }
}

fn is_waiting(item: &QueueItemRecord) -> bool {
    item.state == RecordedQueueItemState::Queued
}

// Whether the engine refused the move because the run had moved on: an interrupt claimed it, or a
// provider continues it.
fn is_invalid_transition(error: &QueueError) -> bool {
    matches!(
        error,
        QueueError::Engine(RunEngineError::Refused(
            RunRefusal::InvalidTransition { .. }
        ))
    )
}

// Whether the run gave way to a newer lead run, a turn its provider started, that took the
// session's turn.
fn is_turn_taken_refusal(error: &QueueError) -> bool {
    matches!(
        error,
        QueueError::Engine(RunEngineError::Refused(RunRefusal::TurnTaken { .. }))
    )
}

fn log_failure(session_id: SessionId, run_id: RunId, error: &QueueError, what: &'static str) {
    tracing::error!(
        session_id = %session_id,
        run_id = %run_id,
        error = error as &(dyn Error + 'static),
        "{what}"
    );
}

// Words for session naming. A file-only message already has its own row.
fn opening_words(body: &QueueItemBody) -> Option<MessageContent> {
    match body {
        QueueItemBody::Message(message) => read_message_words(&message.content),
        QueueItemBody::PlanMessage { plan_message, .. } => Some(
            MessageContent::new(plan_message.kind.label().to_owned())
                .expect("the plan label is visible text"),
        ),
        QueueItemBody::Review { .. } | QueueItemBody::Compaction {} => None,
    }
}
