//! Pause and resume of a live run: each refused unless the caller read the run's current version
//! and the run is in a state the move leaves, and only then is its driver found. A pause writes
//! `pausing` under the version guard, then asks the driver to hold the run at its next tool
//! boundary; a resume asks the driver first and writes `running` under the guard only once the
//! driver took it, so a run whose resume failed still reads as it did. Pause is a toggle: it holds
//! the run at its next tool boundary and queues nothing, and a resume continues a pausing or a
//! paused run.

use std::error::Error;
use std::sync::{Arc, LazyLock, OnceLock, Weak};

use futures::FutureExt;
use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::event::envelope::EventCategory;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::control::{
    AgentRunControlResponse, AgentRunPauseRequest, AgentRunResume, AgentRunResumeRequest,
};
use sidekicks_contracts::run::events::{RunStateChangeState, TurnEndCause};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::run_control::{
    FindTakenMessagesParams, PauseRunParams, ResumeRunParams, TakenMessages,
};
use sidekicks_provider::port::run_pause::{
    ContinuedMessages, ContinuedMessagesError, ContinuedRead, RunPauses, SessionOpening,
};
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::events::log_service::SessionAppendRefusal;

use crate::driver_resolution::{LiveRunDriverError, resolve_live_run_driver};
use crate::interventions::store::run_at_version_statement;
use crate::messaging::paused_queue::PausedMessages;
use crate::run::engine::RunEngine;
use crate::run::engine::errors::{RunEngineError, RunResumeError};
use crate::run::engine::turns::guards::TURN_END_TYPES_SQL;
use crate::run::read::{
    RunRead, RunStateReader, read_helper_lead, read_run_provider, read_run_through,
    safe_run_version,
};
use crate::run::refusals::{RunRefusal, require_expected_version};
use crate::run::state_change::{RunStateChange, RunWriteCompanions, RunWriteError};

// The version guard is the one companion of a pause's or a resume's move.
const VERSION_GUARD_COMPANION_INDEX: usize = 0;

// Whether the run's newest turn end is the restart's cut: interrupted with `daemonRestart`. A
// pause's own end carries no cause, so `IS` reads its missing cause as no match.
static SELECT_NEWEST_TURN_END_IS_RESTART_CUT_SQL: LazyLock<String> = LazyLock::new(|| {
    let restart =
        serde_json::to_value(TurnEndCause::DaemonRestart).expect("a closed word serializes");
    format!(
        "SELECT type = '{interrupted}' AND json_extract(payload, '$.cause') IS '{restart}'
  FROM session_events
  WHERE category = '{category}'
    AND type IN ({turn_ends})
    AND run_id = @run_id
  ORDER BY turn_number DESC
  LIMIT 1",
        interrupted = SessionEventType::AgentTurnInterrupted.as_str(),
        restart = restart.as_str().expect("a closed word serializes as text"),
        category = EventCategory::RunLifecycle.as_str(),
        turn_ends = *TURN_END_TYPES_SQL,
    )
});

// Whether the run's newest lifecycle event is its move from `paused` to `running`.
static SELECT_NEWEST_IS_CONTINUE_SQL: LazyLock<String> = LazyLock::new(|| {
    let paused = serde_json::to_value(RunState::Paused).expect("a closed word serializes");
    format!(
        "SELECT type = '{running}' AND json_extract(payload, '$.previousState') IS '{paused}'
  FROM session_events
  WHERE category = '{category}'
    AND run_id = @run_id
  ORDER BY sequence DESC
  LIMIT 1",
        running = SessionEventType::AgentRunRunning.as_str(),
        paused = paused.as_str().expect("a closed word serializes as text"),
        category = EventCategory::RunLifecycle.as_str(),
    )
});

/// The statements [`RunPauseControl`] prepares on a read connection: the run's row, the provider
/// it runs on, the run's newest turn end and whether it is a provider's helper.
pub const RUN_PAUSE_STATEMENT_CAPACITY: usize = 4;

/// Why a pause or a resume did not finish; each refusal left the run exactly as it was.
#[derive(Debug, thiserror::Error)]
pub enum RunPauseError {
    /// Recovery has made the session read-only.
    #[error(transparent)]
    ReadOnly(SessionAppendRefusal),
    /// The run is unknown, its version is not the one the caller read, or its state does not allow
    /// the move.
    #[error(transparent)]
    Refused(#[from] RunRefusal),
    /// The run's driver was not found: no registered driver answers its provider, or the live run
    /// has no binding.
    #[error(transparent)]
    NoDriver(#[from] LiveRunDriverError),
    /// The run's move was not written for a reason other than a refusal.
    #[error("the run's move was not written")]
    Change(#[source] RunEngineError),
    /// The driver did not take the pause or the resume. A refused pause returned the run to
    /// `running`, and one whose answer never came left it `pausing` for the provider's own report;
    /// a resume moved nothing, its messages given back, or kept when its answer never came.
    #[error("the provider driver did not take the run's pause or resume")]
    Driver(#[source] DriverError),
    /// The driver refused to pause the run, and returning the run to `running` failed too.
    #[error("the driver refused to pause the run ({driver}), and returning it to running failed")]
    NotRestored {
        /// The driver's refusal of the pause.
        driver: DriverError,
        /// The failed return to `running`.
        #[source]
        restore: Box<RunEngineError>,
    },
    /// The messages waiting for the run could not be read; nothing was moved.
    #[error("the messages waiting for the run could not be read")]
    WaitingMessagesUnread(#[source] ContinuedMessagesError),
    /// The resume failed, and giving its messages back, or settling those the provider took,
    /// failed too.
    #[error("the run's resume failed ({resume}), and settling its waiting messages failed")]
    MessagesNotSettled {
        /// Why the resume failed.
        resume: Box<RunPauseError>,
        /// The failed give-back or settle.
        #[source]
        settle: ContinuedMessagesError,
    },
    /// The run resumed with its messages, and marking them delivered failed.
    #[error("the run resumed, and marking its waiting messages delivered failed")]
    MessagesNotAdmitted(#[source] ContinuedMessagesError),
    /// Settling the messages a resume kept, once their outcome was known, failed; they stay kept.
    #[error("settling the messages a resume of the run kept failed")]
    KeptNotSettled(#[source] ContinuedMessagesError),
    /// The provider's record of the messages a resume kept could not be read, so they ended not
    /// delivered for the person to send again, unless ending them failed too.
    #[error("the provider's record of the messages a resume of the run kept could not be read")]
    RecordUnreadable {
        /// The driver's failure to read the record.
        #[source]
        driver: DriverError,
        /// The failed end of the messages, where it failed.
        give_back: Option<ContinuedMessagesError>,
    },
    /// The provider's record of the messages a resume kept was asked for and no answer came, so
    /// they stay kept for the next settle to read it again.
    #[error("the provider did not answer the read of its record of the messages a resume kept")]
    RecordUnanswered(#[source] DriverError),
    /// SQLite refused the run's read, or a stored column does not read as its type.
    #[error("the run's row could not be read")]
    Read(#[from] rusqlite::Error),
    /// The read pool did not run the run's read.
    #[error("the read pool did not run the run's read")]
    Pool(#[from] DatabaseReadError),
}

impl From<RunEngineError> for RunPauseError {
    // A refusal of the move is the call's refusal; any other failure keeps the engine's error.
    fn from(error: RunEngineError) -> Self {
        match error {
            RunEngineError::Refused(refusal) => Self::Refused(refusal),
            other @ (RunEngineError::Change(_)
            | RunEngineError::Released(_)
            | RunEngineError::Gate { .. }
            | RunEngineError::NoSessionPosture { .. }
            | RunEngineError::NoResolvedPosture { .. }
            | RunEngineError::Driver { .. }
            | RunEngineError::LimitInterrupterGone { .. }
            | RunEngineError::LimitInterrupt { .. }
            | RunEngineError::InterruptRelease { .. }
            | RunEngineError::Provider(_)
            | RunEngineError::DaemonTurn(_)
            | RunEngineError::Agent(_)
            | RunEngineError::Draft(_)
            | RunEngineError::Append(_)
            | RunEngineError::Read(_)
            | RunEngineError::Pool(_)
            | RunEngineError::Standing(_)
            | RunEngineError::Several(_)) => Self::Change(other),
        }
    }
}

impl From<RunPauseError> for HandlerError {
    /// A refusal answers by its code, the driver's failure as a driver error answers, and a
    /// provider no driver answers `provider.notFound`; the rest are faults in the daemon. A failed
    /// settle of the messages or return to `running` carries the driver's refusal and still
    /// answers as a fault on purpose: the call was not refused, the daemon failed after it was
    /// accepted.
    fn from(error: RunPauseError) -> Self {
        match error {
            RunPauseError::ReadOnly(refusal) => Self::Refused(refusal.into()),
            RunPauseError::Refused(refusal) => Self::Refused(refusal.into()),
            RunPauseError::NoDriver(lookup) => lookup.into(),
            RunPauseError::Driver(driver) => driver.into(),
            fault @ (RunPauseError::Change(_)
            | RunPauseError::NotRestored { .. }
            | RunPauseError::WaitingMessagesUnread(_)
            | RunPauseError::MessagesNotSettled { .. }
            | RunPauseError::MessagesNotAdmitted(_)
            | RunPauseError::KeptNotSettled(_)
            | RunPauseError::RecordUnreadable { .. }
            | RunPauseError::RecordUnanswered(_)
            | RunPauseError::Read(_)
            | RunPauseError::Pool(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

// A held run answers with its current state without a driver call.
enum ResumeHalt {
    Held(RunRead),
    Failed(RunPauseError),
}

impl From<RunPauseError> for ResumeHalt {
    fn from(failure: RunPauseError) -> Self {
        Self::Failed(failure)
    }
}

/// Pauses and resumes runs. Calls on one run take turns, so a resume never reaches the driver
/// before the pause it follows.
pub struct RunPauseControl {
    pool: Arc<DatabaseReadPool>,
    engine: Arc<RunEngine>,
    providers: Arc<ProviderRegistry>,
    run_lock: KeyedLock<RunId>,
    messages: OnceLock<Weak<dyn PausedMessages>>,
}

impl RunPauseControl {
    /// Pause and resume reading runs through `pool`, moving them through `engine` and reaching each
    /// run's provider through its driver in `providers`.
    pub fn new(
        pool: Arc<DatabaseReadPool>,
        engine: Arc<RunEngine>,
        providers: Arc<ProviderRegistry>,
    ) -> Self {
        Self {
            pool,
            engine,
            providers,
            run_lock: KeyedLock::new(),
            messages: OnceLock::new(),
        }
    }

    /// Register the session delivery queue once the daemon has installed the provider ports.
    pub fn set_messages(&self, messages: Weak<dyn PausedMessages>) {
        self.messages
            .set(messages)
            .expect("one session delivery queue");
    }

    async fn resume_messages(&self, session_id: SessionId) -> Result<(), RunPauseError> {
        if let Some(messages) = self.messages.get().and_then(Weak::upgrade) {
            messages
                .resume(session_id)
                .await
                .map_err(RunPauseError::MessagesNotAdmitted)?;
        }
        Ok(())
    }

    /// Moves a running run to `pausing`, then asks its driver to hold it at its next tool boundary;
    /// the driver reports `paused`. Refuses, nothing moved and no driver found, with
    /// [`RunRefusal::NotFound`] for an unknown run, [`RunRefusal::VersionStale`] when the expected
    /// version is not the run's and [`RunRefusal::InvalidTransition`] for a run that is not
    /// running, then with [`RunPauseError::NoDriver`]. A pause the driver refuses returns the run
    /// to `running`, and one whose answer never came leaves it `pausing`, each failing with
    /// [`RunPauseError::Driver`].
    pub async fn pause(
        &self,
        request: &AgentRunPauseRequest,
    ) -> Result<AgentRunControlResponse, RunPauseError> {
        let run_id = request.target_run_id;
        let _run_hold = self.run_lock.acquire(run_id).await;
        let (run, bound) = self.read_run(run_id).await?;
        require_expected_version(run_id, &run, request.expected_run_version)?;
        if run.state != RunState::Running {
            return Err(RunRefusal::InvalidTransition {
                run_id,
                from_state: run.state,
                to_state: RunStateChangeState::Pausing,
                source: None,
            }
            .into());
        }
        let driver = resolve_live_run_driver(&self.providers, run_id, bound)?;
        let messages = self.messages.get().and_then(Weak::upgrade);
        let hold = match &messages {
            Some(messages) => Some(messages.hold(run.session_id).await),
            None => None,
        };
        let pausing = self
            .move_at_expected_version(run_id, request.expected_run_version, RunStateEntry::Pausing)
            .await?;
        drop(hold);
        match driver
            .pause_run(PauseRunParams {
                session_id: run.session_id,
                run_id,
            })
            .await
        {
            Ok(()) => Ok(run_control_response(run_id, &pausing)),
            // The provider may still hold the run at its boundary and report `paused`.
            Err(unanswered @ DriverError::Unanswered(_)) => Err(RunPauseError::Driver(unanswered)),
            Err(driver_error) => Err(self.restore_running(run_id, driver_error).await),
        }
    }

    /// Asks the driver of a pausing or paused run to continue it from where it stopped, delivering
    /// the messages waiting for it in send order, and moves the run to `running` once the driver
    /// took the resume; the interrupt of every limit the run owes is then handed again, the
    /// messages' mark of delivery failed or not, so none reaches the provider before it runs.
    /// The run is held as being resumed before the one read of it and its provider, so a report
    /// from its provider waits for the resume; the messages are read and marked as the resume's
    /// under the queue's lock on the session, which is let go for the driver's call and taken
    /// again to settle them, so a change to them meanwhile finds them taken. The caller holds no
    /// lock of the queue's. Refuses, nothing read, as a pause does for an unknown run, a stale
    /// version and a run in any other state. The run's session is then opened where no process of
    /// this daemon holds it since its restart, a failed opening failing with
    /// [`RunPauseError::Driver`], nothing moved; then refuses with [`RunPauseError::NoDriver`]. The
    /// driver's params say whether the run's newest turn end is the restart's cut of its pause,
    /// which the continue owes its continuation; a failed read fails with [`RunPauseError::Read`]
    /// or [`RunPauseError::Pool`], nothing moved. A provider's helper the restart cut, whose
    /// session's opening was deferred because its lead is still held, calls no driver: its
    /// waiting messages are kept for its lead's continue to carry as its words, it moves to
    /// `running`, and the lead's continue is handed to the queue, the answer not waiting on it.
    /// A lead whose session's opening was deferred because a run beneath it waits on the person
    /// calls no driver either: its waiting messages are kept and it moves to `running`, its
    /// continue carrying them going with the person's answer that frees the session.
    /// During an interrupt the pause stays in place. An undo or compaction that holds
    /// the lead also answers `paused` or `pausing` and resumes at the hold's release.
    /// A resume the driver refuses moves nothing, gives the
    /// messages back and fails with [`RunPauseError::Driver`], as does one whose answer never
    /// came, which keeps the messages for the provider's own word to settle. A move refused once
    /// the driver took the resume (a process exit ended or interrupted the run meanwhile) refuses
    /// from where the run went and never gives the messages back, the provider holding them. The
    /// answer carries whether the driver reported the pause's hold lost.
    pub async fn resume(
        &self,
        request: &AgentRunResumeRequest,
        continued: &dyn ContinuedMessages,
    ) -> Result<AgentRunControlResponse, RunPauseError> {
        let run_id = request.target_run_id;
        let expected_run_version = request.expected_run_version;
        let _run_hold = self.run_lock.acquire(run_id).await;
        let session = OnceLock::new();
        let session = &session;
        // Set when the run is a helper whose held lead's continue carries it.
        let is_held_lead_continue = OnceLock::new();
        let is_held_lead_continue = &is_held_lead_continue;
        let is_hold_lost = OnceLock::new();
        let is_hold_lost = &is_hold_lost;
        let resumed = self
            .engine
            .resume_run(
                run_id,
                expected_run_version,
                version_guard(run_id, expected_run_version),
                move |run, bound| async move {
                    self.engine
                        .appender
                        .check_call::<AgentRunResume>(&run.session_id)
                        .map_err(RunPauseError::ReadOnly)?;
                    let session_id = *session.get_or_init(|| run.session_id);
                    let independent_owner = bound.as_ref().and_then(|leg| leg.independent_owner);
                    let driver = resolve_live_run_driver(
                        &self.providers,
                        run_id,
                        bound.map(|leg| leg.provider),
                    )
                    .map_err(RunPauseError::from)?;
                    // An independent run uses its own live process. Only a lead or its
                    // native helper can need the session reopened after a restart.
                    let deferred = independent_owner.is_none()
                        && continued
                            .open_session(session_id)
                            .await
                            .map_err(|unopened| {
                                RunPauseError::Driver(DriverError::Internal(unopened))
                            })?
                            == SessionOpening::Deferred;
                    let (is_continuation_owed, is_helper) = self
                        .pool
                        .read(
                            ReadLength::Short,
                            move |reader| -> Result<_, RunPauseError> {
                                Ok((
                                    owes_continuation(reader, &run_id)?,
                                    read_helper_lead(reader, &run_id)?.is_some(),
                                ))
                            },
                        )
                        .await?;
                    // A helper the restart cut under a lead still held with no process, or the
                    // lead itself while a run beneath it waits on the person: the lead's continue
                    // carries it, its waiting messages kept as its words. A lead's continue goes
                    // with the answer that frees it, so only a helper's is handed now.
                    if deferred && (!is_helper || is_continuation_owed) {
                        let hold = continued.hold_session(session_id).await;
                        let read = continued
                            .read(&hold, run_id, run.version, driver.message_handing())
                            .await
                            .map_err(RunPauseError::WaitingMessagesUnread)?;
                        if let ContinuedRead::Held = read {
                            return Err(ResumeHalt::Held(run));
                        }
                        continued.keep(&hold, run_id);
                        if is_helper {
                            is_held_lead_continue.get_or_init(|| ());
                        }
                        // No driver took a resume, so no hold of a pause was lost.
                        is_hold_lost.get_or_init(|| false);
                        return Ok(());
                    }
                    let read = {
                        let hold = continued.hold_session(session_id).await;
                        continued
                            .read(&hold, run_id, run.version, driver.message_handing())
                            .await
                            .map_err(RunPauseError::WaitingMessagesUnread)?
                    };
                    // A held queue cannot authorize a bare resume.
                    let messages = match read {
                        ContinuedRead::Messages(messages) => messages,
                        ContinuedRead::Held => return Err(ResumeHalt::Held(run)),
                    };
                    let params = ResumeRunParams {
                        independent_owner,
                        session_id,
                        run_id,
                        messages,
                        is_continuation_owed,
                    };
                    let resumed = driver.resume_run(params).await;
                    let hold = continued.hold_session(session_id).await;
                    match resumed {
                        Ok(outcome) => {
                            is_hold_lost.get_or_init(|| outcome.is_hold_lost);
                            Ok(())
                        }
                        Err(unanswered @ DriverError::Unanswered(_)) => {
                            // The provider may have taken the messages; its own word settles
                            // them.
                            continued.keep(&hold, run_id);
                            Err(RunPauseError::Driver(unanswered).into())
                        }
                        Err(driver_error) => {
                            let failure = RunPauseError::Driver(driver_error);
                            Err(release(continued, &hold, run_id, failure).await.into())
                        }
                    }
                },
            )
            .await;
        let running = match resumed {
            Ok(running) => running,
            Err(RunResumeError::Unstarted(refused)) => return Err(refused.into()),
            Err(RunResumeError::Driver(ResumeHalt::Failed(failure))) => return Err(failure),
            Err(RunResumeError::Driver(ResumeHalt::Held(run))) => {
                return Ok(run_control_response(run_id, &run));
            }
            Err(RunResumeError::Change(change)) => {
                tracing::warn!(
                    run_id = %run_id,
                    error = &change as &(dyn Error + 'static),
                    "the provider took the run's resume, and its move to running was not written"
                );
                let failure = self
                    .refusal_of_move(run_id, expected_run_version, change)
                    .await;
                let session_id = *session
                    .get()
                    .expect("the driver took a resume it was given");
                let hold = continued.hold_session(session_id).await;
                return Err(self
                    .settle_taken_messages(&hold, run_id, continued, failure)
                    .await);
            }
        };
        let admitted = {
            let hold = continued.hold_session(running.session_id).await;
            continued.admit(&hold, run_id).await
        };
        self.engine.hand_owed_limit_interrupts(run_id);
        // After the write to `running` returned, so the queue's continue reads the helper's fact.
        if is_held_lead_continue.get().is_some() {
            continued.continue_held_lead(running.session_id, run_id);
        }
        let resumed_messages = self.resume_messages(running.session_id).await;
        admitted.map_err(RunPauseError::MessagesNotAdmitted)?;
        resumed_messages?;
        Ok(AgentRunControlResponse {
            hold_lost: is_hold_lost
                .get()
                .expect("the driver took the resume the run moved on")
                .then_some(True::default()),
            ..run_control_response(run_id, &running)
        })
    }

    /// Waits out a pause's or a resume's call on `run_id` already under way, so its outcome is
    /// written when this returns; nothing is moved. Never called under the queue's lock on the
    /// run's session, which a resume holding the run waits for at its read.
    pub async fn wait_out_calls(&self, run_id: RunId) {
        drop(self.run_lock.acquire(run_id).await);
    }

    // Settles the messages a resume the driver took read, its move refused or failed, answering
    // `failure`, or the settle's failure beside it: the provider holds them, so none is given
    // back. A run a process exit left interrupted ended the turn they started, so they are
    // delivered with it; any other is kept, a run still live for the provider's report that it
    // runs, an ended one settled at once by the provider's record.
    async fn settle_taken_messages(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        continued: &dyn ContinuedMessages,
        failure: RunPauseError,
    ) -> RunPauseError {
        let state = match read_run_through::<RunPauseError>(&self.pool, run_id).await {
            Ok(run) => run.map(|run| run.state),
            Err(read) => {
                // The driver accepted this resume. Preserve its messages for
                // reconciliation even if both the change and its reread failed.
                continued.keep(hold, run_id);
                return not_settled(failure, Box::new(read));
            }
        };
        if state == Some(RunState::Interrupted) {
            return match continued.admit(hold, run_id).await {
                Ok(()) => failure,
                Err(admit) => not_settled(failure, admit),
            };
        }
        continued.keep(hold, run_id);
        if !state.is_some_and(RunState::is_terminal) {
            return failure;
        }
        match self.settle_kept_under(hold, run_id, continued).await {
            Ok(()) => failure,
            Err(settle) => not_settled(failure, Box::new(settle)),
        }
    }

    /// A subsequent continue says nothing about an earlier input. While the run
    /// is live admit exact receipts only, retaining every other hand until its end.
    pub(crate) async fn confirm_kept(
        &self,
        session_id: SessionId,
        run_id: RunId,
        continued: &dyn ContinuedMessages,
    ) -> Result<(), RunPauseError> {
        let hold = continued.hold_session(session_id).await;
        let kept = continued.kept(&hold, run_id);
        if kept.is_empty() {
            return Ok(());
        }
        let (run, bound) = self.read_run(run_id).await?;
        if run.session_id != session_id {
            return Err(RunRefusal::NotFound { run_id }.into());
        }
        let driver = resolve_live_run_driver(&self.providers, run_id, bound)?;
        let found = driver
            .find_taken_messages(FindTakenMessagesParams {
                session_id,
                run_id: Some(run_id),
                message_ids: kept.clone(),
            })
            .await
            .map_err(RunPauseError::Driver)?;
        let taken: Vec<_> = kept
            .into_iter()
            .filter(|id| found.taken.contains(id))
            .collect();
        continued
            .settle_kept(&hold, run_id, &taken, &taken)
            .await
            .map_err(RunPauseError::KeptNotSettled)
    }

    /// Settles every message a resume of `run_id` kept once nothing can still take it: after the
    /// run's end, and after its provider process's end, whose own settle ends the run first. Only
    /// a message no live provider process still holds is looked up, by its id, in the provider's
    /// own record: one it holds is delivered with the run, any other given back to go once more
    /// under its own id, so a provider whose process keeps messages past a run's end has them read
    /// at its process's end. A run still live is left to its own end. A record that cannot be read
    /// ends the messages not delivered and fails with [`RunPauseError::RecordUnreadable`]; one
    /// asked for with no answer back keeps them for the next settle and fails with
    /// [`RunPauseError::RecordUnanswered`]; a run unknown or no driver refuses as a resume does.
    pub async fn settle_kept_by_record(
        &self,
        session_id: SessionId,
        run_id: RunId,
        continued: &dyn ContinuedMessages,
    ) -> Result<(), RunPauseError> {
        let hold = continued.hold_session(session_id).await;
        self.settle_kept_under(&hold, run_id, continued).await
    }

    // `settle_kept_by_record` under `hold`, which the caller took.
    async fn settle_kept_under(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        continued: &dyn ContinuedMessages,
    ) -> Result<(), RunPauseError> {
        let writes = continued.kept_writes(hold, run_id);
        if writes.is_empty() {
            return Ok(());
        }
        let (run, bound) = self.read_run(run_id).await?;
        if run.session_id != *hold.key() {
            return Err(RunRefusal::NotFound { run_id }.into());
        }
        if !run.state.is_terminal() {
            return Ok(());
        }
        let driver = resolve_live_run_driver(&self.providers, run_id, bound)?;
        let mut first_error = None;
        for message_ids in writes {
            let found = driver
                .find_taken_messages(FindTakenMessagesParams {
                    session_id: run.session_id,
                    run_id: Some(run_id),
                    message_ids: message_ids.clone(),
                })
                .await;
            let settled = match found {
                Ok(TakenMessages { taken, unreadable }) => {
                    let known: Vec<_> = message_ids
                        .into_iter()
                        .filter(|id| !unreadable.contains(id))
                        .collect();
                    let settled = continued
                        .settle_kept(hold, run_id, &known, &taken)
                        .await
                        .map_err(RunPauseError::KeptNotSettled);
                    if unreadable.is_empty() {
                        settled
                    } else {
                        let failure = RunPauseError::RecordUnreadable {
                            driver: DriverError::Internal(
                                "The provider could not confirm delivery.".into(),
                            ),
                            give_back: continued.fail_kept(hold, run_id, &unreadable).await.err(),
                        };
                        match settled {
                            Ok(()) => Err(failure),
                            Err(error) => Err(not_settled(error, Box::new(failure))),
                        }
                    }
                }
                Err(unanswered @ DriverError::Unanswered(_)) => {
                    Err(RunPauseError::RecordUnanswered(unanswered))
                }
                Err(driver) => Err(RunPauseError::RecordUnreadable {
                    driver,
                    give_back: continued.fail_kept(hold, run_id, &message_ids).await.err(),
                }),
            };
            if let Err(error) = settled {
                if first_error.is_none() {
                    first_error = Some(error);
                } else {
                    tracing::error!(
                        %run_id,
                        error = &error as &(dyn std::error::Error + 'static),
                        "another provider receipt could not be settled"
                    );
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    // The run and the provider it runs on, in one read; an unknown run is refused.
    async fn read_run(
        &self,
        run_id: RunId,
    ) -> Result<(RunRead, Option<ProviderId>), RunPauseError> {
        let read = self
            .pool
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, RunPauseError> {
                    let Some(run) = RunStateReader::new(reader).read_run(&run_id)? else {
                        return Ok(None);
                    };
                    let bound = read_run_provider(reader, &run_id)?.map(|bound| bound.provider);
                    Ok(Some((run, bound)))
                },
            )
            .await?;
        read.ok_or_else(|| RunRefusal::NotFound { run_id }.into())
    }

    // The guard sits in the move's own write, so a run that moved after the read is refused there
    // rather than moved from its new version.
    async fn move_at_expected_version(
        &self,
        run_id: RunId,
        expected_run_version: SafeInt<0>,
        entry: RunStateEntry,
    ) -> Result<RunRead, RunPauseError> {
        match self
            .engine
            .transition(
                RunStateChange::new(run_id, entry),
                version_guard(run_id, expected_run_version),
            )
            .await
        {
            Ok(moved) => Ok(moved),
            Err(error) => Err(self
                .refusal_of_move(run_id, expected_run_version, error)
                .await),
        }
    }

    // What a move written under the version guard fails with: the guard's refusal is the version
    // the caller read gone stale, the run's version now being what the refusal reports.
    async fn refusal_of_move(
        &self,
        run_id: RunId,
        expected_run_version: SafeInt<0>,
        error: RunEngineError,
    ) -> RunPauseError {
        let RunEngineError::Change(
            refused @ RunWriteError::CompanionRefused {
                companion_index: VERSION_GUARD_COMPANION_INDEX,
                ..
            },
        ) = error
        else {
            return error.into();
        };
        match read_run_through::<RunPauseError>(&self.pool, run_id).await {
            Ok(None) => RunRefusal::NotFound { run_id }.into(),
            Ok(Some(now)) => RunRefusal::VersionStale {
                run_id,
                expected_run_version: expected_run_version.get(),
                run_version: now.version,
                source: Some(Box::new(refused)),
            }
            .into(),
            Err(read) => read,
        }
    }

    // Returns a run the driver would not pause to `running`, whose provider never paused, so the
    // move hands again the limits the run owes; a run that left `pausing` while the driver was
    // asked keeps where it went. Answers the error the pause fails with.
    async fn restore_running(&self, run_id: RunId, driver_error: DriverError) -> RunPauseError {
        let back_to_running = RunStateChange {
            expected_state: Some(RunState::Pausing),
            ..RunStateChange::new(
                run_id,
                RunStateEntry::Running {
                    execution_posture: None,
                },
            )
        };
        match self
            .engine
            .transition(back_to_running, RunWriteCompanions::default())
            .await
        {
            Ok(running) => match self.resume_messages(running.session_id).await {
                Ok(()) => RunPauseError::Driver(driver_error),
                Err(error) => error,
            },
            Err(RunEngineError::Refused(RunRefusal::InvalidTransition { from_state, .. }))
                if from_state != RunState::Pausing =>
            {
                RunPauseError::Driver(driver_error)
            }
            Err(restore) => RunPauseError::NotRestored {
                driver: driver_error,
                restore: Box::new(restore),
            },
        }
    }
}

impl RunPauses for RunPauseControl {
    fn confirm_kept<'pauses>(
        &'pauses self,
        session_id: SessionId,
        run_id: RunId,
        continued: &'pauses dyn ContinuedMessages,
    ) -> BoxFuture<'pauses, Result<(), Box<dyn Error + Send + Sync>>> {
        async move { Ok(RunPauseControl::confirm_kept(self, session_id, run_id, continued).await?) }
            .boxed()
    }
}

// The version guard of a move the caller read the run at `expected_run_version` for, as the move's
// one companion.
fn version_guard(run_id: RunId, expected_run_version: SafeInt<0>) -> RunWriteCompanions {
    RunWriteCompanions {
        statements: vec![run_at_version_statement(
            &run_id,
            i64::from(expected_run_version) + 1,
        )],
        ..RunWriteCompanions::default()
    }
}

/// Whether `run_id`'s newest turn end is the restart's cut of its pause, so its continue owes the
/// continuation; a run with no turn end owes nothing. Fails as the read fails.
pub fn owes_continuation(reader: &Connection, run_id: &RunId) -> rusqlite::Result<bool> {
    let is_restart_cut = reader
        .prepare_cached(&SELECT_NEWEST_TURN_END_IS_RESTART_CUT_SQL)?
        .query_row(named_params! { "@run_id": run_id.text().as_str() }, |row| {
            row.get::<_, bool>(0)
        })
        .optional()?;
    Ok(is_restart_cut.unwrap_or(false))
}

/// Whether a continue left the run waiting for a turn. A continue on the original live turn
/// needs no new turn start. Fails as the read fails.
pub fn read_is_continued_with_no_turn(
    reader: &Connection,
    run_id: &RunId,
) -> rusqlite::Result<bool> {
    let is_continue = reader
        .prepare_cached(&SELECT_NEWEST_IS_CONTINUE_SQL)?
        .query_row(named_params! { "@run_id": run_id.text().as_str() }, |row| {
            row.get::<_, bool>(0)
        })
        .optional()?;
    Ok(is_continue.unwrap_or(false)
        && RunStateReader::new(reader)
            .read_open_turn(run_id)?
            .is_none())
}

// Gives the messages a failed resume read back, answering `failure`, or the give-back's failure
// beside it.
async fn release(
    continued: &dyn ContinuedMessages,
    hold: &KeyHold<'_, SessionId>,
    run_id: RunId,
    failure: RunPauseError,
) -> RunPauseError {
    match continued.release(hold, run_id).await {
        Ok(()) => failure,
        Err(release) => not_settled(failure, release),
    }
}

// `failure` with the failed settle of the resume's messages beside it.
fn not_settled(failure: RunPauseError, settle: ContinuedMessagesError) -> RunPauseError {
    RunPauseError::MessagesNotSettled {
        resume: Box::new(failure),
        settle,
    }
}

/// The answer to a run-control call: the run's id with the state and version the call left it at.
pub(crate) fn run_control_response(run_id: RunId, run: &RunRead) -> AgentRunControlResponse {
    AgentRunControlResponse {
        run_id,
        new_state: run.state,
        run_version: safe_run_version(run.version),
        hold_lost: None,
    }
}

#[cfg(test)]
mod tests;
