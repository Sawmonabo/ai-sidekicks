//! The item each run the queue starts or continues opens with: the table of openings whose
//! outcome is not yet written, with the openings an undo's release reserved and the compactions
//! running beside it; the lock a read of a run's opening takes once no hold on the session's lead
//! stands; what the driver is handed for an opening, which a compaction never is; the driver's
//! start of the run's turn with it, given up once a newer lead run, a turn its provider started,
//! took the session's turn, for the engine to give way to that run; and the admission and binding
//! of a turn the daemon starts on a session itself, which opens a session this daemon has not
//! opened as an admitted run does, after a place at the memory gate.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex, MutexGuard};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::repo::mount::WorkspaceId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{
    MessageContent, MessageText, QueueItemId, read_message_words,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    RunOpening, RunOpeningItem, StartRunParams,
};
use sidekicks_provider::driver::run_control::{
    DaemonTurnAdmission, DaemonTurnBinding, DaemonTurnBindingError, DaemonTurnBindingResolver,
    DaemonTurnProcess, InterruptRunRequest,
};
use sidekicks_provider::driver::session_control::RequestedEffort;
use sidekicks_provider::hand_over::brief::frame::ComposedBrief;
use sidekicks_provider::outbound_text::OutboundTextOrigin;
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::run::start_request::DaemonTurnStartRequest;
use sidekicks_session::console_state::read_session_max_steps_per_turn;
use sidekicks_session::queue_store::{
    QueueItemBody, QueueItemReader, QueueItemRecord, QueueMessageBody,
};
use sidekicks_session::run::agent::{RunAgentReader, SessionLead};
use sidekicks_session::run::read::read_turn_taken_through;
use sidekicks_session::run::start_request::{DaemonStopRefusal, RunTurnStart};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

use super::{Placed, QueueAdmission};
use crate::agent_switch::{RunTarget, SettledRunBinding, deliver_brief, prepare_delivery};
use crate::changes::{QueueChangeSignals, QueueKey};
use crate::delivery::OpeningMessages;
use crate::error::QueueError;
use crate::provider_session::errors::ProviderSessionError;

/// The message each run being started or continued opens with, until the start writes its
/// outcome, and beside them the item an undo's release reserved as a run's opening, which the run's
/// read of its opening takes first and which no outcome is ever written for, and each held
/// compaction running, until its end is written. None of them is handed, moved or changed.
#[derive(Default)]
pub(crate) struct RunOpenings {
    table: Mutex<OpeningsTable>,
}

// The openings and the reservations, behind the one mutex.
#[derive(Default)]
struct OpeningsTable {
    by_run: HashMap<RunId, QueueItemRecord>,
    reserved_by_run: HashMap<RunId, QueueItemId>,
    compacting: HashSet<QueueItemId>,
}

/// A waiting item a turn opens with, as the driver is handed it: a message's words with its files,
/// skills, output speed and repository, a review's target, or a plan message's words alone. A
/// compaction opens no turn, so none is ever made of one.
#[derive(Clone)]
pub(super) struct DriverOpening {
    id: QueueItemId,
    /// The item the driver receives.
    pub(super) item: RunOpeningItem,
    output_speed_for_turn: Option<ProviderToken>,
    workspace_id: Option<WorkspaceId>,
}

// A daemon turn's run that got no place at the memory gate: it waited past the delivery timeout,
// or the run was let go while it waited.
#[derive(Debug, thiserror::Error)]
#[error("run {run_id} got no place at the memory gate")]
struct NotPlaced {
    run_id: RunId,
}

/// The mark of a held compaction running, which its drop forgets: under the session's queue lock
/// once its end is written or it was left waiting, or whenever its call is dropped. Its making and
/// its drop each raise the lead's queue, whose rows read the compaction running while it stands.
#[must_use = "a compaction's mark is forgotten as it is dropped"]
pub(crate) struct CompactingMark<'admission> {
    openings: &'admission RunOpenings,
    signals: &'admission QueueChangeSignals,
    item_id: QueueItemId,
    queue: QueueKey,
}

/// The reservation of a run whose start or continue has not yet read its opening: dropped, with
/// no write, at whatever exit leaves before that read, and handed to the read by
/// [`QueueAdmission::take_opening`], which consumes it.
pub(super) struct PendingReservation<'admission> {
    admission: &'admission QueueAdmission,
    run_id: RunId,
}

impl OpeningsTable {
    fn take_candidate<'item, Item: Borrow<QueueItemRecord>>(
        &mut self,
        run_id: RunId,
        candidates: &'item [Item],
    ) -> Option<&'item Item> {
        self.reserved_by_run
            .remove(&run_id)
            .and_then(|reserved| {
                candidates
                    .iter()
                    .find(|candidate| Borrow::<QueueItemRecord>::borrow(*candidate).id == reserved)
            })
            .or_else(|| candidates.first())
    }
}

impl RunOpenings {
    /// Takes the reserved item or first waiting item for return to the draft.
    pub(super) fn take_unsent<'item>(
        &self,
        pending: PendingReservation<'_>,
        candidates: &'item [QueueItemRecord],
    ) -> Option<&'item QueueItemRecord> {
        self.lock()
            .take_candidate(pending.into_run_id(), candidates)
    }

    /// The opening of `run_id`, if one is recorded; a reservation is never one.
    pub(super) fn get(&self, run_id: RunId) -> Option<QueueItemRecord> {
        self.lock().by_run.get(&run_id).cloned()
    }

    /// Forgets the opening of `run_id`, answering it.
    pub(super) fn remove(&self, run_id: RunId) -> Option<QueueItemRecord> {
        self.lock().by_run.remove(&run_id)
    }

    // The table. No holder awaits or panics while it changes, so a poisoned lock still guards a
    // whole table.
    fn lock(&self) -> MutexGuard<'_, OpeningsTable> {
        lock(&self.table)
    }
}

impl OpeningMessages for RunOpenings {
    // One a newer lead run took over waits for that run, whose to hand it is.
    fn is_opening(&self, item: &QueueItemRecord) -> bool {
        item.target_run_id.is_some_and(|run_id| {
            let table = self.lock();
            table
                .by_run
                .get(&run_id)
                .is_some_and(|opening| opening.id == item.id)
                || table.reserved_by_run.get(&run_id) == Some(&item.id)
                || table.compacting.contains(&item.id)
        })
    }

    fn take_reserved(&self, run_id: RunId) -> Option<QueueItemId> {
        self.lock().reserved_by_run.remove(&run_id)
    }
}

impl Drop for CompactingMark<'_> {
    fn drop(&mut self) {
        self.openings.lock().compacting.remove(&self.item_id);
        self.signals.raise_change(&self.queue, true);
    }
}

impl PendingReservation<'_> {
    // The run, the guard spent without its drop.
    fn into_run_id(self) -> RunId {
        ManuallyDrop::new(self).run_id
    }
}

impl Drop for PendingReservation<'_> {
    fn drop(&mut self) {
        self.admission.drop_reservation(self.run_id);
    }
}

impl QueueAdmission {
    /// Guards the reservation of `run_id` for its start or continue, taken first thing, so an exit
    /// before the read of its opening, an error among them, leaves no reservation behind.
    pub(super) fn pending_reservation(&self, run_id: RunId) -> PendingReservation<'_> {
        PendingReservation {
            admission: self,
            run_id,
        }
    }

    /// Takes the session's queue lock for a read of a run's opening, once no hold on the session's
    /// lead stands, as [`crate::delivery::QueueDelivery::hold_session_with_lead_free`] takes it.
    pub(super) async fn hold_session_for_opening(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<KeyHold<'_, SessionId>, QueueError> {
        #[cfg(test)]
        self.head_read_pause.pass().await;
        self.deps
            .delivery
            .hold_session_with_lead_free(&self.deps.session_lock, session_id, Some(run_id))
            .await
    }

    /// Records the opening of the run `pending` guards among `candidates`, the waiting items its
    /// read found, and answers it: the item reserved for the run when `candidates` still holds it,
    /// else the first. The run's reservation is taken whatever is answered, so a read that finds
    /// nothing to open with leaves none behind. Called under the session's queue lock.
    pub(super) fn take_opening<Candidate: Borrow<QueueItemRecord> + Clone>(
        &self,
        pending: PendingReservation<'_>,
        candidates: &[Candidate],
    ) -> Option<Candidate> {
        let run_id = pending.into_run_id();
        let mut table = self.deps.openings.lock();
        let opening = table.take_candidate(run_id, candidates)?;
        let item = Borrow::<QueueItemRecord>::borrow(opening).clone();
        table.by_run.insert(run_id, item);
        Some(opening.clone())
    }

    /// Waits while `item_id`, the opening of the queued run `run_id`, stays handed to the provider,
    /// which starts a turn of its own with it that a run of its own takes: until a lead run holds
    /// the session's turn or the hand ends, read again at each change of the session's runs and
    /// at the end of that hand. Answers `false` once the daemon's stop or the session's close ends
    /// the wait, which leaves the run as it is. Never called under the session's queue lock; fails
    /// as a read fails.
    pub(super) async fn wait_out_handed_opening(
        &self,
        session_id: SessionId,
        run_id: RunId,
        item_id: QueueItemId,
    ) -> Result<bool, QueueError> {
        let mut run_changes = self.run_changes.follow(session_id);
        let mut hand_end = self.deps.delivery.follow_hand_end(item_id);
        let mut stopping = self.stopping.subscribe();
        // Read after following both, so a change before the follow is seen here.
        while self.deps.delivery.is_handed(&item_id)
            && !read_turn_taken_through::<QueueError>(&self.deps.pool, run_id).await?
        {
            let followed = tokio::select! {
                _ = stopping.wait_for(|is_stopping| *is_stopping) => return Ok(false),
                changed = run_changes.changed() => changed,
                changed = hand_end.changed() => changed,
            };
            if followed.is_err() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Reserves `item_id` as the opening of `run_id`, replacing any earlier reservation of the run,
    /// so the run's next read of its opening takes it whatever the queue's order says and no hand,
    /// take-back or reorder moves it meanwhile. Called under the session's queue lock.
    pub(crate) fn reserve_opening(&self, run_id: RunId, item_id: QueueItemId) {
        self.deps
            .openings
            .lock()
            .reserved_by_run
            .insert(run_id, item_id);
    }

    /// The opening to release if the deferred resume fails before taking it.
    pub(crate) fn reserved_opening(&self, run_id: RunId) -> Option<QueueItemId> {
        self.deps
            .openings
            .lock()
            .reserved_by_run
            .get(&run_id)
            .copied()
    }

    /// Marks the held compaction `item` as running, so no hand, removal, reorder or edit takes it,
    /// until the answer is dropped; `None` when another call holds the mark. Called under the
    /// session's queue lock.
    pub(crate) fn mark_compacting(&self, item: &QueueItemRecord) -> Option<CompactingMark<'_>> {
        // Its own statement, so the table's lock is let go before a mark exists to drop.
        let is_free = self.deps.openings.lock().compacting.insert(item.id);
        if !is_free {
            return None;
        }
        let queue = QueueKey {
            session_id: item.session_id,
            child_handle: None,
        };
        // A change no item event records, so the queue's rows are read again from the first.
        self.deps.signals.raise_change(&queue, true);
        Some(CompactingMark {
            openings: &self.deps.openings,
            signals: &self.deps.signals,
            item_id: item.id,
            queue,
        })
    }

    /// The held compactions running now, which the queue's rows read as running.
    pub fn compacting_items(&self) -> HashSet<QueueItemId> {
        self.deps.openings.lock().compacting.clone()
    }

    /// Drops the reservation of `run_id`, writing nothing, so the item waits as any message does.
    pub(crate) fn drop_reservation(&self, run_id: RunId) {
        self.deps.openings.lock().reserved_by_run.remove(&run_id);
    }

    /// Drops the reservation of `run_id` only while it still names `item_id`, leaving one a later
    /// undo made in its place.
    pub(crate) fn drop_reservation_naming(&self, run_id: RunId, item_id: QueueItemId) {
        let mut table = self.deps.openings.lock();
        if table.reserved_by_run.get(&run_id) == Some(&item_id) {
            table.reserved_by_run.remove(&run_id);
        }
    }

    /// Reads the lead, its initial goal and the admitted account before settling a pending move.
    pub(super) async fn settle_before_run(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<(SettledRunBinding, Option<String>), QueueError> {
        let (agent, account, goal) = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let runs = RunAgentReader::new(reader);
                let agent = runs.read_agent_binding(&session_id, &run_id)?;
                let account = runs.read_admitted_account(&session_id, &run_id)?;
                let goal = runs.read_initial_goal(&agent)?;
                Ok::<_, QueueError>((agent, account, goal))
            })
            .await?;
        let target = RunTarget {
            is_fresh: false,
            lead: SessionLead {
                agent_id: agent.agent_id,
                binding: agent.binding,
            },
            account,
        };
        let binding = if let Some(pending) = agent.pending_switch {
            Arc::clone(self.switches.require_port()?)
                .settle_before_run(agent.agent_id, pending.switch.switch_id, target)
                .await
                .map_err(QueueError::Switch)?
        } else {
            SettledRunBinding {
                target,
                hand_over: None,
            }
        };
        Ok((binding, goal))
    }

    /// Starts a daemon turn carrying just the brief on the target provider. Failure to admit,
    /// open or deliver the turn fails the pending move.
    pub async fn send_hand_over(
        self: &Arc<Self>,
        session_id: SessionId,
        target: RunTarget,
        brief: Arc<ComposedBrief>,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let provider = target.lead.binding.provider_name.clone();
        let driver = self.deps.providers.lookup(&provider)?;
        let execution_posture = self
            .deps
            .provider_sessions
            .read_execution_posture(session_id, target.account.clone(), Some(&target))
            .await?;
        let opening = DriverOpening::for_brief();
        let start_driver = Arc::clone(&driver);
        let admission = Arc::clone(self);
        RunHost::start_daemon_turn(
            self.deps.engine.as_ref(),
            DaemonTurnStartRequest {
                session_id,
                provider,
                admitted_provider_account_id: target.account.clone(),
                execution_posture,
                is_provider_started: false,
                start_turn: Box::new(move |run_id| {
                    let admission = Arc::clone(&admission);
                    let driver = Arc::clone(&start_driver);
                    let target = target.clone();
                    let brief = Arc::clone(&brief);
                    let opening = opening.clone();
                    async move {
                        match admission
                            .take_place(
                                &target.lead.binding.provider_name,
                                target.account.clone(),
                                driver.as_ref(),
                                session_id,
                                run_id,
                            )
                            .await?
                        {
                            Placed::Admitted => {}
                            Placed::Released | Placed::TimedOut => {
                                return Err(
                                    Box::new(NotPlaced { run_id }) as Box<dyn Error + Send + Sync>
                                );
                            }
                        }
                        admission
                            .start_driver(
                                session_id,
                                run_id,
                                driver,
                                opening,
                                Some((&target, Some(&brief))),
                            )
                            .await
                            .map_err(box_start_failure)
                    }
                    .boxed()
                }),
                interrupt_turn: Box::new(move |run_id| {
                    let driver = Arc::clone(&driver);
                    async move {
                        driver
                            .interrupt_run(InterruptRunRequest {
                                run_id,
                                reason: None,
                            })
                            .await?;
                        Ok(())
                    }
                    .boxed()
                }),
            },
        )
        .await?;
        Ok(())
    }

    /// The turn start of `run_id` opening with `opening`: the driver's start of it once the run's
    /// setup gates pass, and its interrupt. The start is given up before the driver is asked when
    /// a newer lead run took the session's turn, or a continue's opening, refused as the driver
    /// refuses a start for a turn in flight; the engine then gives way to that run.
    pub(super) fn turn_start(
        self: &Arc<Self>,
        session_id: SessionId,
        run_id: RunId,
        driver: &Arc<dyn ProviderDriver>,
        opening: DriverOpening,
        execution_posture: ExecutionPosture,
        binding: Option<Arc<SettledRunBinding>>,
    ) -> RunTurnStart {
        let workspace_id = opening.workspace_id;
        let start_driver = {
            let admission = Arc::clone(self);
            let driver = Arc::clone(driver);
            move || {
                let admission = Arc::clone(&admission);
                let driver = Arc::clone(&driver);
                let opening = opening.clone();
                let binding = binding.clone();
                async move {
                    let started = admission
                        .start_driver(
                            session_id,
                            run_id,
                            driver,
                            opening,
                            binding.as_deref().map(|binding| {
                                (
                                    &binding.target,
                                    binding
                                        .hand_over
                                        .as_ref()
                                        .map(|hand_over| hand_over.brief.as_ref()),
                                )
                            }),
                        )
                        .await;
                    if let Some(hand_over) = binding
                        .as_ref()
                        .and_then(|binding| binding.hand_over.as_ref())
                        && !started
                            .as_ref()
                            .is_err_and(|error| DaemonStopRefusal::is_among_causes(error))
                    {
                        hand_over.settle(started.is_ok()).await?;
                    }
                    started.map_err(box_start_failure)
                }
                .boxed()
            }
        };
        let interrupt_driver = {
            let driver = Arc::clone(driver);
            move || {
                let driver = Arc::clone(&driver);
                async move {
                    driver
                        .interrupt_run(InterruptRunRequest {
                            run_id,
                            reason: None,
                        })
                        .await
                        .map_err(|error| Box::new(error) as Box<dyn Error + Send + Sync>)
                }
                .boxed()
            }
        };
        RunTurnStart {
            run_id,
            workspace_id,
            parent_run: None,
            execution_posture,
            start_driver: Box::new(start_driver),
            interrupt_driver: Box::new(interrupt_driver),
        }
    }

    async fn read_run_agent(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<AgentId, QueueError> {
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(RunAgentReader::new(reader).read_agent(&session_id, &run_id)?)
            })
            .await
    }

    // Opens the session's provider session once the setup gates have made its working folder,
    // waits for its process to settle, then hands the driver the run's opening on the run's own
    // binding, opened on the leg the process settled on. A newer lead run that took the session's
    // turn, or a continue's opening, before the driver call gives the start up, opening nothing,
    // refused as the driver refuses a start for a turn in flight.
    async fn start_driver(
        &self,
        session_id: SessionId,
        run_id: RunId,
        driver: Arc<dyn ProviderDriver>,
        opening: DriverOpening,
        binding: Option<(&RunTarget, Option<&ComposedBrief>)>,
    ) -> Result<ExecutionPosture, QueueError> {
        let DriverOpening {
            id: opening_id,
            item,
            output_speed_for_turn,
            ..
        } = opening;
        let turn_in_flight = || QueueError::from(DriverError::SessionTurnInFlight { session_id });
        if binding.is_none() {
            let current = self
                .deps
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, QueueError>(QueueItemReader::new(reader).get(&opening_id)?)
                })
                .await?;
            if current.and_then(|current| current.target_run_id) != Some(run_id) {
                return Err(turn_in_flight());
            }
        }
        if read_turn_taken_through::<QueueError>(&self.deps.pool, run_id).await? {
            return Err(turn_in_flight());
        }
        let target = binding.map(|(target, _)| target);
        self.deps
            .provider_sessions
            .open(session_id, run_id, target)
            .await?;
        self.settle_session(session_id, driver.as_ref()).await?;
        let binding_id = self
            .deps
            .provider_sessions
            .open_run_binding(run_id, session_id, DaemonTurnProcess::LiveOnly)
            .await?;
        let agent_id = match target {
            Some(target) => target.lead.agent_id,
            None => self.read_run_agent(session_id, run_id).await?,
        };
        let step_bound = read_step_bound(&self.deps.pool, session_id).await?;
        let selection = target.map(|target| &target.lead.binding);
        let mut params = StartRunParams {
            run_id,
            opening: RunOpening {
                session_id,
                binding_id,
                agent_id,
                message_id: opening_id,
                item,
            },
            conversation_history: None,
            origin: OutboundTextOrigin::HumanText,
            model: selection.map(|binding| binding.model_id.clone()),
            larger_window: selection.and_then(|binding| binding.larger_window),
            effort: selection
                .and_then(|binding| binding.effort.clone())
                .map(RequestedEffort::from_token),
            output_speed: selection.and_then(|binding| binding.output_speed.clone()),
            options: selection
                .and_then(|binding| binding.options.as_ref())
                .map_or_else(Vec::new, |options| options.as_slice().to_vec()),
            output_speed_for_turn,
            delivery: None,
            output_schema: None,
            step_bound,
        };
        if let Some((_, Some(brief))) = binding {
            deliver_brief(
                brief,
                driver,
                Arc::clone(&self.deps.provider_sessions),
                params,
            )
            .await
        } else {
            let delivery = prepare_delivery(&self.deps.provider_sessions, &mut params)?;
            driver.start_run(params).await?;
            Ok(delivery
                .sent()
                .ok_or(ProviderSessionError::NoPosture { session_id })?)
        }
    }
}

impl DriverOpening {
    /// A brief sent alone has the daemon's own message id and no words from the person.
    pub(super) fn for_brief() -> Self {
        Self {
            id: QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is a queue item id"),
            item: RunOpeningItem::Message {
                content: MessageText::new(String::new()).expect("an empty message has no NUL"),
                attachments: Vec::new(),
                skills: Vec::new(),
            },
            output_speed_for_turn: None,
            workspace_id: None,
        }
    }

    /// `opening` as the driver is handed it; `None` for a compaction, which runs before any turn
    /// opens.
    pub(super) fn of(opening: &QueueItemRecord) -> Option<Self> {
        let item = match &opening.body {
            QueueItemBody::Message(message) => return Some(Self::of_message(opening.id, message)),
            QueueItemBody::Review { target } => RunOpeningItem::Review { target: *target },
            QueueItemBody::Compaction {} => return None,
            // A plan message opens its run as a message of its words alone.
            QueueItemBody::PlanMessage { text, .. } => RunOpeningItem::Message {
                attachments: Vec::new(),
                skills: Vec::new(),
                content: text.clone().into(),
            },
        };
        Some(Self {
            id: opening.id,
            item,
            output_speed_for_turn: None,
            workspace_id: None,
        })
    }

    /// The person's message `message`, the item `id`, as the driver is handed it: its words with
    /// its files and skill picks, and the turn's own output speed and repository, which ride a
    /// message only.
    pub(super) fn of_message(id: QueueItemId, message: &QueueMessageBody) -> Self {
        Self {
            id,
            item: RunOpeningItem::Message {
                attachments: message.attachment_ids(),
                skills: message.skills.clone().unwrap_or_default(),
                content: message.provider_words().clone(),
            },
            output_speed_for_turn: message.output_speed_for_turn.clone(),
            workspace_id: message.workspace_id,
        }
    }
}

impl DaemonTurnBindingResolver for QueueAdmission {
    fn open_daemon_turn_binding(
        &self,
        run_id: RunId,
        session_id: SessionId,
        process: DaemonTurnProcess,
    ) -> BoxFuture<'_, Result<DaemonTurnBinding, DaemonTurnBindingError>> {
        async move {
            let not_recorded = |error: QueueError| DaemonTurnBindingError::BindingNotRecorded {
                session_id,
                source: Box::new(error),
            };
            let mut spend = self.watch_spend(session_id);
            if !self
                .wait_for_spend(session_id, run_id, &mut spend)
                .await
                .map_err(not_recorded)?
            {
                return Err(DaemonTurnBindingError::NotAdmitted {
                    session_id,
                    source: Box::new(NotPlaced { run_id }),
                });
            }
            // A process this daemon opened is bound as it stands: the turn may be opening on that
            // process's own task, so it waits for no settle a transition queued behind it holds. A
            // live-only turn opens none: the bind checks the process under its own lock, so one
            // let go meanwhile answers `NoProviderSession`.
            if process == DaemonTurnProcess::OpenWhenAbsent
                && !self.deps.provider_sessions.is_opened(session_id)
            {
                let (provider, admitted_account, driver) = self
                    .admit_session_account(session_id)
                    .await
                    .map_err(|error| not_admitted(session_id, error))?;
                // The process start waits its turn at the gate, weighed on the admitted account;
                // the place is the run's until the run ends.
                let placed = self
                    .take_place(
                        &provider,
                        admitted_account,
                        driver.as_ref(),
                        session_id,
                        run_id,
                    )
                    .await
                    .map_err(|error| not_admitted(session_id, error))?;
                match placed {
                    Placed::Admitted => {}
                    Placed::Released | Placed::TimedOut => {
                        return Err(DaemonTurnBindingError::NotAdmitted {
                            session_id,
                            source: Box::new(NotPlaced { run_id }),
                        });
                    }
                }
                self.deps
                    .provider_sessions
                    .open(session_id, run_id, None)
                    .await
                    .map_err(|error| binding_not_opened(session_id, error))?;
                self.settle_session(session_id, driver.as_ref())
                    .await
                    .map_err(not_recorded)?;
            }
            let binding_id = self
                .deps
                .provider_sessions
                .open_run_binding(run_id, session_id, process)
                .await
                .map_err(|error| binding_not_opened(session_id, error))?;
            let agent_id = self
                .read_run_agent(session_id, run_id)
                .await
                .map_err(not_recorded)?;
            let step_bound = read_step_bound(&self.deps.pool, session_id)
                .await
                .map_err(not_recorded)?;
            if process != DaemonTurnProcess::LiveOnly {
                self.deps
                    .provider_sessions
                    .refuse_stopping(session_id)
                    .map_err(|error| not_recorded(error.into()))?;
            }
            let delivery = self
                .deps
                .provider_sessions
                .posture_for_delivery(session_id, run_id)
                .map_err(|error| not_recorded(error.into()))?;
            Ok(DaemonTurnBinding {
                delivery,
                binding_id,
                agent_id,
                step_bound,
            })
        }
        .boxed()
    }

    fn admit_daemon_turn(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<DaemonTurnAdmission, DaemonTurnBindingError>> {
        async move {
            let (_provider, admitted_provider_account_id, _driver) = self
                .admit_session_account(session_id)
                .await
                .map_err(|error| not_admitted(session_id, error))?;
            let execution_posture = self
                .deps
                .provider_sessions
                .read_execution_posture(session_id, admitted_provider_account_id.clone(), None)
                .await
                .map_err(|error| not_admitted(session_id, error))?;
            Ok(DaemonTurnAdmission {
                admitted_provider_account_id,
                execution_posture,
            })
        }
        .boxed()
    }
}

// A start's failure as the engine reads it: the driver's own error boxed bare, since the queue's
// wrapping of it is transparent and would hide it from a walk of the failure's causes, and any
// other failure whole.
fn box_start_failure(error: QueueError) -> Box<dyn Error + Send + Sync> {
    if let QueueError::Driver(driver_error) = error {
        return Box::new(driver_error);
    }
    Box::new(error)
}

// A daemon turn on `session_id` whose admission failed: a refusal kept for the client to read by
// its code, as a handler would answer it, and any other failure a fault.
fn not_admitted(session_id: SessionId, failure: impl Into<HandlerError>) -> DaemonTurnBindingError {
    refusal_or_fault(session_id, failure.into(), |fault| {
        DaemonTurnBindingError::NotAdmitted {
            session_id,
            source: Box::new(fault),
        }
    })
}

// A daemon turn's process open or binding on `session_id` that failed: a process let go before its
// binding has none to run on, a refusal (a session closed or a provider missing meanwhile) is kept
// for the client to read by its code, and any other failure leaves the binding unopened.
fn binding_not_opened(
    session_id: SessionId,
    error: ProviderSessionError,
) -> DaemonTurnBindingError {
    if let ProviderSessionError::NotOpen { session_id } = error {
        return DaemonTurnBindingError::NoProviderSession { session_id };
    }
    refusal_or_fault(session_id, error.into(), |fault| {
        DaemonTurnBindingError::BindingNotRecorded {
            session_id,
            source: Box::new(fault),
        }
    })
}

// `failure` on `session_id` as a handler reads it: its refusal kept as `Refused`, and any fault
// answered as `fault` makes it.
fn refusal_or_fault(
    session_id: SessionId,
    failure: HandlerError,
    fault: impl FnOnce(HandlerError) -> DaemonTurnBindingError,
) -> DaemonTurnBindingError {
    match failure {
        HandlerError::Refused(refusal) => DaemonTurnBindingError::Refused {
            session_id,
            refusal: Box::new(refusal),
        },
        failure @ (HandlerError::Internal(_) | HandlerError::Canceled) => fault(failure),
    }
}

/// The session's bound on the steps each turn can take.
pub(super) async fn read_step_bound(
    pool: &DatabaseReadPool,
    session_id: SessionId,
) -> Result<Option<SafeInt<1>>, QueueError> {
    pool.read(ReadLength::Short, move |reader| {
        Ok::<_, QueueError>(read_session_max_steps_per_turn(reader, &session_id)?)
    })
    .await
}

/// Words used to name a session before its first message is recorded. A file-only message
/// already has its own row by this point.
pub(super) fn opening_words(body: &QueueItemBody) -> Option<MessageContent> {
    match body {
        QueueItemBody::Message(message) => read_message_words(&message.content),
        QueueItemBody::PlanMessage { plan_message, .. } => Some(
            MessageContent::new(plan_message.kind.label().to_owned())
                .expect("the plan label is visible text"),
        ),
        QueueItemBody::Review { .. } | QueueItemBody::Compaction {} => None,
    }
}
