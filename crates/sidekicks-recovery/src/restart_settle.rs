//! The restart first settles pending faster-model retries and unaccepted queue changes.
//! It does so before a run end could expire an accepted retry. It then handles a lead a person's
//! continue left running before any turn, moved back to `paused`, its continue lost; the paused
//! leads and the runs still in progress, re-armed from the log before a resume of the session's
//! conversation, with any paused helpers beside work in progress; the runs still
//! live that no resume took, failed as no provider session came back, or with the provider's own
//! words where it refused the resume, a lead the person paused or was pausing kept paused, each
//! judged stopping or not by the stops read before the first of them settles, so a lead's own end
//! never clears the stop its helper waits on; the open turns of runs that had already ended, before
//! their unresolved interventions, whose expiry would drop the limit a turn ends with; then the
//! asks, the choices and the held plans those ended runs left open. The pass uses requests
//! captured at startup or read after a rebuild. Each write checks the rows it read. The recovery
//! pass settles each session it finds so, and `Continue from here` settles a damaged one.

use std::collections::BTreeSet;
use std::error::Error;
use std::sync::Arc;

use rusqlite::Connection;
use sidekicks_approval::service::{ApprovalService, ApprovalServiceError};
use sidekicks_approval::store::ApprovalRequestReader;
use sidekicks_artifact::plans::service::{PlanError, PlansService};
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_queue::delivery::run_end::{seed_opening_ends, stop_message_ends_with_receipts};
use sidekicks_queue::delivery::{DeliveryError, QueueDelivery};
use sidekicks_session::driver_resolution::{LiveRunDriverError, read_run_driver};
use sidekicks_session::interventions::store::{
    InterruptedRequest, read_interrupted_requests, settle_request_after_restart,
};
use sidekicks_session::queue_store::QueueItemReader;
use sidekicks_session::run::engine::RunEngine;
use sidekicks_session::run::engine::errors::RunEngineError;
use sidekicks_session::run::engine::settle::WaitingReceipts;
use sidekicks_session::run::pause::read_is_continued_with_no_turn;
use sidekicks_session::run::provider_choice::run_end::{
    read_ended_runs_with_open_choices, settle_open_choices_of_ended_run,
};
use sidekicks_session::run::read::{
    LiveRun, RunRead, RunStateReader, SessionRun, read_run_provider,
};
use sidekicks_session::run::restart::{read_has_own_stop, read_is_run_stopping};
use sidekicks_session::run::state_change::{RunStateChange, RunWriteCompanions};
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::events::session::append_lock::SessionAppendHold;
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventAppender, SessionEventDraftError, SessionEventLinkage,
};
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

use crate::resumed_runs::receipts::WaitingMessages;

/// The statements the settle's own reads run: the one-session listings of its live runs, its
/// pending retries, and its ended runs with an open turn, with a pending ask and with an open
/// choice, an ended run's choice settle (its row, the newest request of each dialog and whether it
/// was settled since), the row of a run a resume took that has ended since, whether a running
/// lead's newest move is a continue, and the messages waiting for a lead the person's stop of the
/// service ends with the provider it runs on, pending helper dispatches, and a paused lead's open
/// turn. The listing that stop settles is the start's, counted there.
pub const RESTART_SETTLE_STATEMENT_CAPACITY: usize = 14;

/// What the restart settle reads and writes through.
pub struct RestartSettleDeps {
    /// The reads of what the restart left.
    pub reads: Arc<DatabaseReadPool>,
    /// The appends of the retries' and the choices' settlements.
    pub appender: Arc<SessionEventAppender>,
    /// The runs' ends and their open turns and interventions.
    pub run_engine: Arc<RunEngine>,
    /// The cancels of the asks an ended run left pending.
    pub approvals: Arc<ApprovalService>,
    /// The reopening of the plans a restart's lost requests held.
    pub plans: Arc<PlansService>,
    /// The drivers, found by the provider each run is bound to, whose record of a run's
    /// conversation says which of its waiting messages it took before the person's Stop.
    pub providers: Arc<ProviderRegistry>,
    /// Identifies messages awaiting a held continuation's own receipt at stop.
    pub delivery: QueueDelivery,
}

/// Settles what a restart left in one session.
pub struct RestartSettle {
    deps: RestartSettleDeps,
}

/// The runs a settle found live, by what became of them: left live by a resume, or ended in the
/// state the settle or the resume's finalize ended them in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RestartTally {
    /// The runs a resume took that are still live and not paused.
    pub(crate) resumed: u64,
    /// The runs ended `failed`.
    pub(crate) failed: u64,
    /// The runs ended `interrupted`: under a pending interrupt, at a step or spend limit, or with
    /// their turn gone at a resume.
    pub(crate) interrupted: u64,
    /// The runs ended `stopped` at a token limit their log still owed.
    pub(crate) stopped: u64,
}

/// A session's live runs past their queue at a restart: those in progress, a pausing run among
/// them, each re-armed, the ones among them a pending stop of their own wins over, and those the
/// person paused. A paused lead's open turn can still be running on a lasting service.
#[derive(Debug, Default)]
pub(crate) struct RearmedRuns {
    /// The runs in progress, re-armed from the log.
    pub(crate) in_progress: Vec<LiveRun>,
    /// The runs in progress a stop of their own waits on, which no resume continues; a helper
    /// beneath a stopping lead is not among them, since its resume settles it.
    pub(crate) stopping: BTreeSet<RunId>,
    /// Paused runs that do not need their own provider check.
    pub(crate) paused_run_ids: Vec<RunId>,
}

/// How a settle ends the live runs no resume took.
#[derive(Clone, Copy, Debug)]
pub(crate) enum LiveRunsEnd<'detail> {
    /// After a restart, a `failed` end carrying the provider's own words where it gave any.
    AfterRestart(Option<&'detail FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>),
    /// At the person's stop of the service: no run fails with words, and the messages waiting for
    /// each run end in its write, one its provider took admitted into it and a lead message
    /// put back into the draft whole.
    AtStop,
}

/// What a settle of a session's live runs did: its tally, and the runs it ended `failed`.
#[derive(Debug, Default)]
pub(crate) struct LiveSettlement {
    /// The runs counted by what became of them.
    pub(crate) tally: RestartTally,
    /// The runs the settle itself ended `failed`, in the order it read them.
    pub(crate) failed_run_ids: Vec<RunId>,
}

/// Why a restart settle stopped short; what it wrote before is kept, and a later settle takes up
/// what it left.
#[derive(Debug, thiserror::Error)]
pub enum RestartSettleError {
    /// A read of what the restart left failed.
    #[error("what the restart left could not be read")]
    Read(#[from] rusqlite::Error),
    /// The read pool failed the read.
    #[error("what the restart left could not be read")]
    Pool(#[from] DatabaseReadError),
    /// A paused lead's host could not be read.
    #[error("could not check the paused conversation's host")]
    Host(#[source] DriverError),
    /// A pending request's settlement broke a check of its event.
    #[error("a pending request's settlement could not be drafted")]
    RetryDraft(#[from] SessionEventDraftError),
    /// A pending request's settlement was not written.
    #[error("a pending request's settlement was not written")]
    Retry(#[from] SessionEventAppendError),
    /// The service's stop came before a step; what the steps before it wrote is kept, and the next
    /// start settles the rest.
    #[error("the service's stop came before the session was settled")]
    Stopped,
    /// A run, its turns, its interventions or its choices could not be settled.
    #[error("a run the restart left could not be settled")]
    Run(#[from] RunEngineError),
    /// A direct input was left in flight when the daemon stopped.
    #[error("a helper message could not be settled")]
    Delivery(#[from] DeliveryError),
    /// Runs the settle at the person's stop of the service could not end; every other run it
    /// reached was settled.
    #[error("runs live at the stop could not be settled")]
    RunsAtStop(#[from] SettleFailures<RunEngineError>),
    /// An ended run's pending asks could not be canceled.
    #[error("an ended run's pending asks could not be canceled")]
    Approvals(#[from] SettleFailures<ApprovalServiceError>),
    /// A held plan could not be reopened.
    #[error("a plan a lost request held could not be reopened")]
    Plans(#[from] PlanError),
}

// Why the driver of a run the Stop ends was not found: its binding's read failed, or no driver
// answers the run, which the Stop meets by asking no provider.
#[derive(Debug, thiserror::Error)]
enum TakenAskError {
    #[error("the run's provider could not be read")]
    Read(#[from] rusqlite::Error),
    #[error("the run's provider could not be read")]
    Pool(#[from] DatabaseReadError),
    #[error("no driver answers the run")]
    Driver(#[from] LiveRunDriverError),
}

impl RestartSettle {
    /// A settle over `deps`.
    pub fn new(deps: RestartSettleDeps) -> Self {
        Self { deps }
    }

    /// Settles previously dispatched helper inputs, including on runs that already ended.
    /// Moves back to `paused` each lead a
    /// person's continue left running before any turn, whose continue the restart lost, then
    /// re-arms the runs in progress and the paused leads from the log, including paused helpers
    /// beside work in progress. Answers the runs in progress, those a pending stop of their
    /// own wins over, and the paused runs. Fails at the first read or write that fails, or with
    /// `Stopped`, `stop` read before each step.
    pub(crate) async fn rearm_live(
        &self,
        session_id: SessionId,
        is_under_stop: bool,
        stop: &CancellationToken,
    ) -> Result<RearmedRuns, RestartSettleError> {
        check_stop(Some(stop))?;
        // A terminal, independent or paused helper can bypass resume entirely.
        // Check outstanding writes before any binding can be replaced.
        let helpers = self
            .read(move |reader| {
                QueueItemReader::new(reader).pending_helper_dispatches(Some(&session_id))
            })
            .await?;
        for target in helpers {
            check_stop(Some(stop))?;
            self.settle_helper_dispatches(target, is_under_stop).await?;
        }
        let live_runs = self.read_live_runs(session_id).await?;
        let running_leads: Vec<RunId> = live_runs
            .iter()
            .filter(|live_run| live_run.is_lead() && live_run.run.state == RunState::Running)
            .map(|live_run| live_run.run_id)
            .collect();
        // Such a lead kept its continue's messages only in memory, so it reads paused again and
        // the person's next continue sends them.
        let held_leads = self
            .read_runs_where(running_leads, read_is_continued_with_no_turn)
            .await?;
        let mut rearmed = RearmedRuns::default();
        let mut paused = Vec::new();
        for mut live_run in live_runs {
            // The queue recovers independent starts. A process from the previous daemon
            // cannot keep an independent turn or its native helper's pause alive.
            if live_run.independent_owner.is_some() {
                continue;
            }
            if held_leads.contains(&live_run.run_id) {
                check_stop(Some(stop))?;
                let back_to_paused = RunStateChange {
                    expected_state: Some(RunState::Running),
                    ..RunStateChange::new(live_run.run_id, RunStateEntry::Paused)
                };
                live_run.run = self
                    .deps
                    .run_engine
                    .transition(back_to_paused, RunWriteCompanions::default())
                    .await?;
            }
            match live_run.run.state {
                // A queued run waits for the queue's own delivery; no live run is a terminal one.
                RunState::Queued
                | RunState::Completed
                | RunState::Interrupted
                | RunState::Stopped
                | RunState::Failed => {}
                RunState::Paused
                    if !live_run.is_lead() || !self.may_keep_turn(&live_run).await? =>
                {
                    rearmed.paused_run_ids.push(live_run.run_id);
                    paused.push(live_run);
                }
                RunState::Paused
                | RunState::Starting
                | RunState::Running
                | RunState::WaitingForApproval
                | RunState::WaitingForInput
                | RunState::Pausing => {
                    check_stop(Some(stop))?;
                    self.deps.run_engine.rearm_after_restart(&live_run).await?;
                    rearmed.in_progress.push(live_run);
                }
            }
        }
        let in_progress: Vec<RunId> = rearmed.in_progress.iter().map(|run| run.run_id).collect();
        rearmed.stopping = self.read_runs_where(in_progress, read_has_own_stop).await?;
        // A paused lead can continue later even if no provider is opened now.
        // A paused helper left alone settles interrupted instead.
        for live_run in &paused {
            if live_run.is_lead() || !rearmed.in_progress.is_empty() {
                check_stop(Some(stop))?;
                self.deps.run_engine.rearm_after_restart(live_run).await?;
            }
        }
        Ok(rearmed)
    }

    // A run receives either direct helper writes or relays to the owning agent.
    // A relay's saved conversation can confirm delivery even under stop, when
    // no process may start and no retry may be reserved.
    async fn settle_helper_dispatches(
        &self,
        target: SessionRun,
        is_under_stop: bool,
    ) -> Result<(), RestartSettleError> {
        let (session, run) = (target.session_id, target.run_id);
        let delivery = &self.deps.delivery;
        let mut writes = delivery
            .helper_dispatches_after_restart(session, run)
            .await?;
        if writes.is_empty() {
            return Ok(());
        }
        let relayed = writes.iter().all(|item| item.relay().is_some());
        let stopping = is_under_stop
            || self
                .read(move |reader| read_is_run_stopping(reader, &run))
                .await?;
        if relayed || !stopping {
            let retry = (relayed && !stopping).then_some(delivery);
            let receipts = self
                .read_receipts(WaitingMessages::dispatched(target, &writes), retry)
                .await?;
            delivery
                .admit_taken_after_restart(run, &receipts.taken)
                .await?;
            writes.retain(|item| {
                if retry.is_some() {
                    receipts.unreadable.contains(&item.id)
                } else {
                    !receipts.taken.contains(&item.id)
                }
            });
        }
        if !writes.is_empty() {
            delivery.fail_unread_after_restart(&writes).await?;
        }
        Ok(())
    }

    /// Ends each run of `session_id` still live
    /// that `resumed` does not name by `end`: after a restart as
    /// [`RunEngine::settle_run_after_restart`] decides, a `failed` end carrying its words, and at
    /// the person's stop of the service as [`RunEngine::settle_run_at_stop`] decides, writing under
    /// `hold` where the caller holds the session's appends and reading `stop`, where the caller has
    /// one, before each step. After a restart, whether a stop wins over each run is read for all of
    /// them before the first settles, since a lead's own end discharges the stop its helper waits
    /// on, so the order the runs settle in decides nothing.
    /// A run `resumed` names is counted resumed while it is live and not paused, a pausing run
    /// among them since its pause is still to land, nowhere while it is paused, and by its end
    /// where the resume's finalize ended it. Fails at the first read or write that fails, or with
    /// `Stopped`.
    pub(crate) async fn settle_live(
        &self,
        session_id: SessionId,
        resumed: &BTreeSet<RunId>,
        end: LiveRunsEnd<'_>,
        hold: Option<&SessionAppendHold>,
        stop: Option<&CancellationToken>,
    ) -> Result<LiveSettlement, RestartSettleError> {
        check_stop(stop)?;
        // A damaged session was excluded from the startup settlement. Its append
        // hold keeps the newly rebuilt rows private until the repair completes.
        if let Some(hold) = hold {
            self.settle_interrupted(session_id, None, Some(hold))
                .await?;
        }
        let live_runs = self.read_live_runs(session_id).await?;
        // The Stop's table reads no run's own stop, so no stopping set is read for it.
        let stopping = match end {
            LiveRunsEnd::AfterRestart(_) => {
                let unsettled: Vec<RunId> = live_runs
                    .iter()
                    .filter(|live_run| {
                        live_run.run.state != RunState::Queued
                            && !resumed.contains(&live_run.run_id)
                    })
                    .map(|live_run| live_run.run_id)
                    .collect();
                self.read_runs_where(unsettled, read_is_run_stopping)
                    .await?
            }
            LiveRunsEnd::AtStop => BTreeSet::new(),
        };
        let mut settlement = LiveSettlement::default();
        for live_run in &live_runs {
            if resumed.contains(&live_run.run_id) {
                // A paused run the resume named stays paused, so it is counted nowhere.
                if live_run.run.state != RunState::Paused {
                    settlement.tally.resumed += 1;
                }
                continue;
            }
            check_stop(stop)?;
            let settled = self
                .settle_run(live_run, end, stopping.contains(&live_run.run_id), hold)
                .await?;
            if settled.state == RunState::Failed {
                settlement.failed_run_ids.push(live_run.run_id);
            }
            settlement.tally.count_end(settled.state);
        }
        let ended_at_resume: Vec<RunId> = resumed
            .iter()
            .filter(|run_id| !live_runs.iter().any(|live_run| live_run.run_id == **run_id))
            .copied()
            .collect();
        if !ended_at_resume.is_empty() {
            let ended = self
                .read(move |reader| {
                    let runs = RunStateReader::new(reader);
                    ended_at_resume
                        .iter()
                        .map(|run_id| runs.read_run(run_id))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .await?;
            for run in ended.into_iter().flatten() {
                settlement.tally.count_end(run.state);
            }
        }
        Ok(settlement)
    }

    /// Settles every live run at the person's stop of the service, session by session, each in
    /// one write as [`RunEngine::settle_run_at_stop`] decides, its waiting messages ending in it,
    /// until `deadline`; a run cut there, every run after it and every run whose settle failed are
    /// left to the next start. Fails as the listing's read fails, or with every run's failure once
    /// the rest are settled.
    pub async fn settle_at_stop(&self, deadline: Instant) -> Result<(), RestartSettleError> {
        let mut live_runs = self
            .read(|reader| RunStateReader::new(reader).list_live_runs(None))
            .await?;
        live_runs.sort_by_key(|live_run| live_run.run.session_id);
        let mut settled_runs = Vec::new();
        for live_run in &live_runs {
            // A spent bound settles nothing more, so no settle starts inside the timer's last tick;
            // what is left stays live for the next start.
            if Instant::now() >= deadline {
                break;
            }
            let settle = self.settle_run(live_run, LiveRunsEnd::AtStop, false, None);
            let Ok(settled) = timeout_at(deadline, settle).await else {
                break;
            };
            // A refused write, a damaged session's among them, holds back no other session.
            settled_runs.push(settled);
        }
        settle_all(settled_runs, "settling the live runs at the stop")?;
        Ok(())
    }

    /// Finishes settlement after the repair releases its append hold. The startup pass
    /// skipped this session. Recheck the grants of leads still paused, including those
    /// whose pause just landed, before the session takes calls again.
    pub(crate) async fn finish_repair(
        &self,
        session_id: SessionId,
    ) -> Result<(), RestartSettleError> {
        self.settle_ended(session_id, None).await?;
        for run in self.read_live_runs(session_id).await? {
            if run.is_lead() && run.run.state == RunState::Paused {
                self.deps.run_engine.rearm_after_restart(&run).await?;
            }
        }
        Ok(())
    }

    /// Settles what `session_id`'s runs that had ended left open: their open turns, then their
    /// interventions with no outcome, their pending asks and the cards of workflow waits no one
    /// holds, their unsettled choices and the plans a lost request held, reading `stop`, where the
    /// caller has one, before each step. Fails at the first step that fails, or with `Stopped`.
    pub(crate) async fn settle_ended(
        &self,
        session_id: SessionId,
        stop: Option<&CancellationToken>,
    ) -> Result<(), RestartSettleError> {
        let engine = &self.deps.run_engine;
        check_stop(stop)?;
        let with_open_turns = self
            .read(move |reader| {
                RunStateReader::new(reader).list_ended_runs_with_open_turns(Some(&session_id))
            })
            .await?;
        engine
            .end_open_turns_of_ended_runs(&run_ids(&with_open_turns))
            .await?;
        check_stop(stop)?;
        engine.settle_unresolved_of_ended_runs(session_id).await?;
        check_stop(stop)?;
        let with_pending_asks = self
            .read(move |reader| {
                ApprovalRequestReader::new(reader).list_ended_runs_with_pending(Some(&session_id))
            })
            .await?;
        for run in with_pending_asks {
            self.deps
                .approvals
                .cancel_pending_for_run(run.run_id)
                .await?;
        }
        // A workflow wait's card whose wait ended while the daemon was down, before its withdraw.
        self.deps
            .approvals
            .cancel_unheld_wait_asks(session_id)
            .await?;
        check_stop(stop)?;
        let with_open_choices = self
            .read(move |reader| read_ended_runs_with_open_choices(reader, Some(&session_id)))
            .await?;
        for run in with_open_choices {
            settle_open_choices_of_ended_run(&self.deps.reads, &self.deps.appender, run.run_id)
                .await?;
        }
        check_stop(stop)?;
        self.deps
            .plans
            .end_holds_lost_at_restart(session_id)
            .await?;
        Ok(())
    }

    // Ends `live_run` by `end`, after a restart with `is_stopping` saying whether a stop of its own
    // wins over it, under `hold` where the caller holds the run's session.
    async fn settle_run(
        &self,
        live_run: &LiveRun,
        end: LiveRunsEnd<'_>,
        is_stopping: bool,
        hold: Option<&SessionAppendHold>,
    ) -> Result<RunRead, RunEngineError> {
        let engine = &self.deps.run_engine;
        let run_id = live_run.run_id;
        let at_stop = matches!(end, LiveRunsEnd::AtStop);
        let mut waiting = Vec::new();
        // Stop settles all waiting items. A cold restart without a resume needs a receipt
        // only for an opening seed that could have reached the wire before `running`.
        if live_run.is_lead()
            && live_run.run.state != RunState::Queued
            && (at_stop || live_run.run.state == RunState::Starting)
        {
            waiting = self
                .deps
                .reads
                .read(ReadLength::Short, move |reader| {
                    let snapshot = reader.unchecked_transaction()?;
                    let queue = QueueItemReader::new(&snapshot);
                    let mut pending = Vec::new();
                    for item in queue.list_waiting_for_run(&run_id)? {
                        // Stop still settles every item. A relay held locally
                        // has no outstanding write to look up in its owner's file.
                        let needs_receipt = if at_stop {
                            item.relay().is_none() || queue.relay_needs_receipt(&item)?
                        } else {
                            item.body.is_hand_off_seed()
                        };
                        if needs_receipt {
                            pending.push(item);
                        }
                    }
                    Ok::<_, RunEngineError>(pending)
                })
                .await?;
        }
        let held = self
            .deps
            .delivery
            .held_continue_messages(live_run.run.session_id);
        let mut receipts = match WaitingMessages::of(&held, live_run, &waiting) {
            Some(messages) => self.read_receipts(messages, None).await?,
            None => WaitingReceipts::default(),
        };
        match end {
            LiveRunsEnd::AfterRestart(provider_words) => {
                let companions = seed_opening_ends(&waiting, run_id, &receipts.taken)?;
                engine
                    .settle_run_after_restart(
                        live_run,
                        is_stopping,
                        provider_words,
                        companions,
                        hold,
                    )
                    .await
            }
            LiveRunsEnd::AtStop => {
                // A held lead's continuation owns only its own receipts.
                // Helper writes have a separate direct hand.
                held.add_at_stop(run_id, &mut receipts);
                engine
                    .settle_run_at_stop(live_run, stop_message_ends_with_receipts, &receipts, hold)
                    .await
            }
        }
    }

    // Only a positive record admits an item. Only proven absence permits a retry.
    async fn read_receipts(
        &self,
        messages: WaitingMessages,
        retry: Option<&QueueDelivery>,
    ) -> Result<WaitingReceipts, RunEngineError> {
        let SessionRun { session_id, run_id } = messages.target;
        let driver =
            match read_run_driver::<TakenAskError>(&self.deps.reads, &self.deps.providers, run_id)
                .await
            {
                Ok(driver) => driver,
                Err(TakenAskError::Driver(unasked)) => {
                    tracing::warn!(
                        session_id = %session_id,
                        run_id = %run_id,
                        error = &unasked as &(dyn Error + 'static),
                        "no driver can confirm delivery before the run ends"
                    );
                    return Ok(messages.unreadable());
                }
                Err(TakenAskError::Read(failure)) => return Err(failure.into()),
                Err(TakenAskError::Pool(failure)) => return Err(failure.into()),
            };
        Ok(messages
            .read(&self.deps.reads, driver.as_ref(), retry)
            .await)
    }

    /// Settle the startup snapshot once. Only a session still closed for its rebuild
    /// takes a fresh reading. The move guard leaves a request that changed alone.
    pub(crate) async fn settle_interrupted(
        &self,
        session_id: SessionId,
        snapshot: Option<&[InterruptedRequest]>,
        hold: Option<&SessionAppendHold>,
    ) -> Result<(), RestartSettleError> {
        let rebuilt;
        let requests = if let Some(snapshot) = snapshot {
            snapshot
        } else {
            rebuilt = self
                .read(move |reader| read_interrupted_requests(reader, Some(&session_id)))
                .await?;
            &rebuilt
        };
        for request in requests {
            let settlement = settle_request_after_restart(request)?;
            let linkage = SessionEventLinkage {
                transactional_prelude: vec![settlement.statement],
                ..SessionEventLinkage::default()
            };
            let appended = match hold {
                Some(hold) => {
                    self.deps
                        .appender
                        .append_held(hold, settlement.event, linkage)
                        .await
                }
                None => self.deps.appender.append(settlement.event, linkage).await,
            };
            match appended {
                Ok(_receipt) => {}
                Err(error) if error.refused_statement_index().is_some() => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    async fn read<Output: Send + 'static>(
        &self,
        read: impl FnOnce(&Connection) -> rusqlite::Result<Output> + Send + 'static,
    ) -> Result<Output, RestartSettleError> {
        self.deps
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, RestartSettleError>(read(reader)?)
            })
            .await
    }

    // Reopen a paused lead only to check a recorded turn that could still be running.
    async fn may_keep_turn(&self, run: &LiveRun) -> Result<bool, RestartSettleError> {
        let run_id = run.run_id;
        let provider = self
            .read(move |reader| {
                if RunStateReader::new(reader)
                    .read_open_turn(&run_id)?
                    .is_none()
                {
                    return Ok(None);
                }
                Ok(read_run_provider(reader, &run_id)?.map(|bound| bound.provider))
            })
            .await?;
        let Some(provider) = provider else {
            return Ok(false);
        };
        let driver = match self.deps.providers.lookup(&provider) {
            Ok(driver) => driver,
            Err(error) => {
                tracing::warn!(
                    %run_id,
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "no driver can check this paused turn"
                );
                return Ok(false);
            }
        };
        driver
            .may_keep_turn(run.run.session_id)
            .await
            .map_err(RestartSettleError::Host)
    }

    async fn read_live_runs(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<LiveRun>, RestartSettleError> {
        self.read(move |reader| RunStateReader::new(reader).list_live_runs(Some(&session_id)))
            .await
    }

    // Those of `run_ids` that `is_matching` answers true for, read in one go.
    async fn read_runs_where(
        &self,
        run_ids: Vec<RunId>,
        is_matching: fn(&Connection, &RunId) -> rusqlite::Result<bool>,
    ) -> Result<BTreeSet<RunId>, RestartSettleError> {
        self.read(move |reader| {
            let mut matching = BTreeSet::new();
            for run_id in run_ids {
                if is_matching(reader, &run_id)? {
                    matching.insert(run_id);
                }
            }
            Ok(matching)
        })
        .await
    }
}

impl RestartTally {
    /// Adds `other`'s counts to these.
    pub(crate) fn add(&mut self, other: Self) {
        self.resumed += other.resumed;
        self.failed += other.failed;
        self.interrupted += other.interrupted;
        self.stopped += other.stopped;
    }

    // Counts a run that ended in `state`; a run still live or completed is counted nowhere.
    fn count_end(&mut self, state: RunState) {
        match state {
            RunState::Failed => self.failed += 1,
            RunState::Interrupted => self.interrupted += 1,
            RunState::Stopped => self.stopped += 1,
            // A run the settle left, as it read it or as it moved since.
            RunState::Queued
            | RunState::Starting
            | RunState::Running
            | RunState::WaitingForApproval
            | RunState::WaitingForInput
            | RunState::Pausing
            | RunState::Paused
            | RunState::Completed => {}
        }
    }
}

// The stop's word before a step, where the caller has a stop: a step past it would write what the
// next start settles again.
fn check_stop(stop: Option<&CancellationToken>) -> Result<(), RestartSettleError> {
    match stop {
        Some(stop) if stop.is_cancelled() => Err(RestartSettleError::Stopped),
        _ => Ok(()),
    }
}

fn run_ids(runs: &[SessionRun]) -> Vec<RunId> {
    runs.iter().map(|run| run.run_id).collect()
}
