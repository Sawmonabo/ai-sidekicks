//! How a run reaches its provider: a send's run and a turn the daemon or its provider starts on a
//! session pass `starting`, every setup gate and the driver's start before `running`; an
//! interrupted run is continued on its next turn through the gates and the driver again; a paused
//! run is resumed, written `running` only once its driver took the resume. What a run whose
//! failed setup or continue ends with, a start that gave way to a newer lead run of its session
//! among them, and the release of what its gates took, are here too.

use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_HANDLE_MAX_LEN;
use sidekicks_contracts::run::control::{RunFailureCategory, StopTrigger};
use sidekicks_contracts::run::events::RunStateChangeState;
use sidekicks_contracts::run::failure_cause::{
    DaemonFailureOrigin, RunFailureCause, RunRefusedOrigin,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::{
    bound_failure_detail, is_session_turn_in_flight,
};
use sidekicks_provider::driver::error_causes::{driver_setup_failure, read_provider_failure_words};
use sidekicks_provider::driver::run_control::DriverRunRefusal;
use sidekicks_provider::run::start_request::DaemonTurnStartRequest;
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::admission::StartingWork;
use sidekicks_workspace::run_setup_gates::{
    RunSetupContext, RunSetupGateError, RunTerminalContext, RunTerminalReleaseError,
};
use tokio::sync::SetOnce;

use crate::queue_store::{QueueItemReader, take_over_interrupted_statement};
use crate::run::agent::RunAgentReader;
use crate::run::daemon_turn::queue_daemon_turn_run;
use crate::run::engine::errors::{RunEngineError, RunResumeError};
use crate::run::engine::live::{ContinuingGuard, StartInFlightGuard, StartingGuard, StartingRun};
use crate::run::engine::{RunEngine, with_cleanup_failures};
use crate::run::read::{
    RunProvider, RunRead, RunStateReader, read_run_provider, read_turn_taken_through,
};
use crate::run::refusals::{RunRefusal, require_expected_version};
use crate::run::start_request::{
    AfterDelivery, DaemonStopRefusal, RunContinueRequest, RunStartRequest, RunTurnStart,
    RunningCompanions,
};
use crate::run::state_change::{RunStateChange, RunWriteCompanions};

// The states a resume continues: a run still finishing its step, or one already held.
const RESUMABLE_STATES: [RunState; 2] = [RunState::Pausing, RunState::Paused];

// The failure a start records when the driver's words fit nothing.
static DRIVER_START_FAILURE_FALLBACK: LazyLock<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>> =
    LazyLock::new(|| {
        FreeFormText::new("The provider could not start the run".to_owned())
            .expect("the fallback is non-blank and within the cap")
    });

// The failure a gate's refusal records when its words fit nothing.
static SETUP_FAILURE_FALLBACK: LazyLock<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>> =
    LazyLock::new(|| {
        FreeFormText::new("The run's setup failed".to_owned())
            .expect("the fallback is non-blank and within the cap")
    });

impl RunEngine {
    /// A continuation may reach the driver before the running event commits.
    /// A stop that won admission leaves the queue's existing item for recovery.
    pub(super) fn admit_start(&self, run_id: RunId) -> Result<StartingWork, RunEngineError> {
        self.appender
            .begin_start()
            .ok_or_else(|| RunEngineError::Driver {
                run_id,
                source: Box::new(DaemonStopRefusal),
            })
    }

    /// Whether a start of `run_id` in this engine is in flight, from just before its `starting`
    /// write until its driver has it or the start returned: the run's own start opens its
    /// provider process and records its binding, a daemon's turn's included.
    pub fn is_start_in_flight(&self, run_id: RunId) -> bool {
        lock(&self.live).starts_in_flight.contains_key(&run_id)
    }

    /// Starts a queued run: `starting`, every setup gate in order, the driver's start,
    /// then `running` stamped with the posture sent. A gate's
    /// failure ends the run `failed` with the gate's failure as its cause, unless an interrupt
    /// claimed or ended it first, and is returned; a run interrupted in its gates is never handed
    /// to the driver; a driver step the daemon's stop refused ([`DaemonStopRefusal`]) writes no
    /// end, the run left `starting`, and is returned; any other failure of the driver's ends the
    /// run `failed` and is returned, and so does a
    /// `running` write that fails once the driver has the run, after the driver's turn is
    /// interrupted. A lead run whose driver step is refused for a turn in flight while a newer lead
    /// run of its session, a turn its provider started, counts as current gives way to it: it
    /// ends `stopped` and returns [`RunRefusal::TurnTaken`]. An interrupt that
    /// arrives after the gates is routed once the start settles (see `RunEngine::route_interrupt`).
    pub async fn start_run(&self, request: RunStartRequest<'_>) -> Result<RunRead, RunEngineError> {
        let RunStartRequest {
            turn:
                RunTurnStart {
                    run_id,
                    workspace_id,
                    parent_run,
                    execution_posture,
                    start_driver,
                    interrupt_driver,
                },
            opening_words,
            provider,
            output_speed,
            running_companions,
        } = request;
        // Resolve the driver before writing, including for an explicit reset.
        let carried_output_speed = match output_speed {
            Some(speed) => Some((
                speed,
                self.providers
                    .descriptor(&provider)
                    .map_err(RunEngineError::Provider)?,
            )),
            None => None,
        };
        // Marked before the write, so no reader sees the run `starting` and not being started.
        let admission = self.admit_start(run_id)?;
        let start_in_flight = StartInFlightGuard::new(&self.live, run_id);
        let starting = self
            .change(
                RunStateChange {
                    expected_state: Some(RunState::Queued),
                    ..RunStateChange::new(run_id, RunStateEntry::Starting)
                },
                RunWriteCompanions::default(),
                None,
            )
            .await?;
        drop(admission);
        let entry = Arc::new(StartingRun {
            is_claimable: AtomicBool::new(true),
            is_interrupted: AtomicBool::new(false),
            has_ended: AtomicBool::new(false),
            settled: SetOnce::new(),
        });
        lock(&self.live).starting.insert(run_id, Arc::clone(&entry));
        let mut guard = StartingGuard {
            live: &self.live,
            run_id,
            entry: Arc::clone(&entry),
            has_driver_run: false,
        };

        let gated = self
            .gates
            .assert_run_ready(&RunSetupContext {
                run_id,
                session_id: starting.session_id,
                opening_words,
                workspace_id,
                parent_run,
                execution_posture,
            })
            .await;
        entry.is_claimable.store(false, Ordering::Release);
        if let Err(source) = gated {
            let gate_error = RunEngineError::Gate {
                run_id,
                source: Box::new(source),
            };
            if entry.is_interrupted.load(Ordering::Acquire) {
                return Err(gate_error);
            }
            return Err(self.fail_setup(run_id, gate_error).await);
        }
        // An interrupt may have landed while a gate ran; a run no longer starting is not started.
        let after_gates = self.require_run(run_id).await?;
        if entry.is_interrupted.load(Ordering::Acquire) || after_gates.state != RunState::Starting {
            let refusal: RunEngineError = RunRefusal::InvalidTransition {
                run_id,
                from_state: after_gates.state,
                to_state: RunStateChangeState::Running,
                source: None,
            }
            .into();
            // An end written while a gate ran let go only what the gates held by then; what a gate
            // took after it is let go here. An end still to come lets go everything itself.
            if !after_gates.state.is_terminal() {
                return Err(refusal);
            }
            let released = self
                .release_gates_after_end(run_id, &after_gates)
                .await
                .map_err(RunEngineError::from);
            return Err(with_cleanup_failures(
                refusal,
                [released],
                "starting a run that ended during its gates failed, and a terminal hook failed",
            ));
        }
        // The gate resolves the initial posture. Opening the conversation can still move it.
        if self
            .execution_postures
            .resolved_posture_for(&run_id)
            .is_none()
        {
            return Err(self
                .fail_setup(run_id, RunEngineError::NoResolvedPosture { run_id })
                .await);
        }

        // Held before the driver starts, since the driver may report the settled state at once.
        if let Some(speed) = carried_output_speed {
            lock(&self.live).carried_output_speeds.insert(run_id, speed);
        }
        let (takeover, opening) = match running_companions {
            Some(RunningCompanions::TakeOver) => (true, None),
            Some(RunningCompanions::Opening(build)) => (false, Some(build)),
            None => (false, None),
        };
        let delivered = match start_driver().await {
            Ok(posture) => Ok(posture),
            Err(source) if source.is::<AfterDelivery>() => {
                Err(RunEngineError::Driver { run_id, source })
            }
            Err(source) => {
                // The stop is no failure of the run, so no end is written; the run stays `starting`
                // for the stop's settle of the runs it finds live, or the next start's.
                if DaemonStopRefusal::is_among_causes(&*source as &(dyn Error + 'static)) {
                    return Err(RunEngineError::Driver { run_id, source });
                }
                let driver_error = self
                    .driver_step_failure(starting.session_id, run_id, source)
                    .await;
                if let RunEngineError::Refused(RunRefusal::TurnTaken { .. }) = driver_error {
                    return Err(self.yield_start(run_id, driver_error).await);
                }
                let companions = opening.map_or_default(|build| build(Some(&driver_error)));
                return Err(self.fail_start(run_id, driver_error, companions).await);
            }
        };
        guard.has_driver_run = true;
        drop(start_in_flight);
        // Settle delivery before releasing a waiting interrupt. Only one transition
        // out of starting can win, so both can carry the same admission.
        let receipt = opening.map_or_default(|build| build(None));
        let running = match delivered {
            Ok(posture) => {
                let companions = if takeover {
                    let now = WireInstant::now();
                    RunWriteCompanions {
                        statements: vec![take_over_interrupted_statement(
                            &starting.session_id,
                            &run_id,
                            &now,
                        )],
                        ..RunWriteCompanions::default()
                    }
                } else {
                    receipt.clone()
                };
                self.change(
                    RunStateChange {
                        expected_state: Some(RunState::Starting),
                        ..RunStateChange::new(
                            run_id,
                            RunStateEntry::Running {
                                execution_posture: Some(posture),
                            },
                        )
                    },
                    companions,
                    None,
                )
                .await
            }
            Err(error) => Err(error),
        };
        match running {
            Ok(run) => Ok(run),
            Err(running_error) => {
                // A turn left running after a local failure would hold the session.
                // The failed transition checks that the running write did not land.
                let interrupted = interrupt_driver()
                    .await
                    .map_err(|source| RunEngineError::Driver { run_id, source });
                let ended = self.end_failed_start(run_id, &running_error, receipt).await;
                Err(with_cleanup_failures(
                    running_error,
                    [interrupted, ended],
                    "recording a started run running failed, and ending its turn or the run failed",
                ))
            }
        }
    }

    /// Starts a turn the daemon starts on a session itself, such as a goal, as the
    /// session's own run: `agent.run.queued` naming the session's lead and no parent, then the
    /// start [`RunEngine::start_run`] makes, its setup gates given no queue item, and returns the
    /// new run's id once it is `running`. A turn the provider started takes the session from a
    /// current lead run waiting on the person, which ends `stopped` with `turnTaken` and its asks
    /// with it, since its own turn is gone. Refuses with [`RunRefusal::SessionTurnHeld`], writing
    /// nothing: a turn the provider started while a lead run of the session runs, pauses or rests
    /// paused, and a turn the daemon starts while a lead run of the session is queued or live, or
    /// a lead message waits for the session's interrupted lead run, whose continue is the
    /// session's next turn; a turn in a process of its own is neither refused nor the session's
    /// lead run.
    /// The run of a provider's own turn takes over, in its `running` write, the lead messages
    /// waiting for the session's interrupted lead runs, so a turn that fails to open leaves them
    /// where they were. Fails as [`RunEngine::start_run`] does: a turn whose driver step is
    /// refused for a turn in flight while a newer lead run, a turn its provider started, counts as
    /// current gives way to it, ending `stopped` with [`RunRefusal::TurnTaken`].
    pub(crate) async fn start_daemon_turn(
        &self,
        request: DaemonTurnStartRequest,
    ) -> Result<RunId, RunEngineError> {
        let session_id = request.session_id;
        let lead_agent = self
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, RunEngineError>(RunAgentReader::new(reader).read_lead_agent(&session_id)?)
            })
            .await?;
        if request.is_provider_started {
            self.end_lead_run_held_on_person(session_id).await?;
        }
        let run_id = queue_daemon_turn_run(&self.appender, &request, lead_agent).await?;
        let DaemonTurnStartRequest {
            provider,
            execution_posture,
            is_provider_started,
            start_turn,
            interrupt_turn,
            ..
        } = request;
        let expected = provider.clone();
        self.start_run(RunStartRequest {
            turn: RunTurnStart {
                run_id,
                workspace_id: None,
                parent_run: None,
                execution_posture,
                start_driver: Box::new(move || start_turn(run_id, expected.clone())),
                interrupt_driver: Box::new(move || interrupt_turn(run_id)),
            },
            opening_words: None,
            provider,
            output_speed: None,
            running_companions: is_provider_started.then_some(RunningCompanions::TakeOver),
        })
        .await?;
        Ok(run_id)
    }

    /// Continues the interrupted run `request.turn.run_id` on its next turn, admitted from the item
    /// whose words `request.opening_words` carries: every setup gate again, as at a start, the
    /// driver's start of the turn, then `running` stamped with the posture sent. Provider reports
    /// wait for that write. A gate or driver failure leaves the run interrupted.
    /// Every terminal hook releases what the gates took for the continue. Returns
    /// [`RunRefusal::TurnTaken`] where the driver was
    /// refused for a turn in flight while a newer lead run of its session counts as current; a
    /// `running` write that fails once the driver started the turn does so after the turn is
    /// interrupted. Fails with [`RunRefusal::InvalidTransition`] for a run that does not read
    /// interrupted or is already being continued.
    pub async fn continue_run(
        &self,
        request: RunContinueRequest,
    ) -> Result<RunRead, RunEngineError> {
        let RunContinueRequest {
            turn:
                RunTurnStart {
                    run_id,
                    workspace_id,
                    parent_run,
                    execution_posture,
                    start_driver,
                    interrupt_driver,
                },
            opening_words,
        } = request;
        let run = self.require_run(run_id).await?;
        if run.state != RunState::Interrupted {
            return Err(continue_refusal(run_id, &run, false));
        }
        let _admission = self.admit_start(run_id)?;
        let entry = lock(&self.live)
            .insert_continuing(run_id, false)
            .ok_or_else(|| continue_refusal(run_id, &run, true))?;
        let _settles_on_exit = ContinuingGuard {
            live: &self.live,
            run_id,
            entry: Arc::clone(&entry),
        };
        let continued = async {
            self.gates
                .assert_run_ready(&RunSetupContext {
                    run_id,
                    session_id: run.session_id,
                    opening_words,
                    workspace_id,
                    parent_run,
                    execution_posture,
                })
                .await
                .map_err(|source| RunEngineError::Gate {
                    run_id,
                    source: Box::new(source),
                })?;
            self.execution_postures
                .resolved_posture_for(&run_id)
                .ok_or(RunEngineError::NoResolvedPosture { run_id })?;
            let delivered = match start_driver().await {
                Ok(posture) => posture,
                Err(source) => {
                    return Err(self
                        .driver_step_failure(run.session_id, run_id, source)
                        .await);
                }
            };
            entry.is_turn_started.store(true, Ordering::Release);
            self.change(
                RunStateChange {
                    expected_state: Some(RunState::Interrupted),
                    ..RunStateChange::new(
                        run_id,
                        RunStateEntry::Running {
                            execution_posture: Some(delivered),
                        },
                    )
                },
                RunWriteCompanions::default(),
                None,
            )
            .await
        }
        .await;
        match continued {
            Ok(run) => Ok(run),
            Err(continue_error) => {
                // A turn the driver started for a continue that was never recorded is
                // interrupted, the run keeping its interrupted end; a run that ended meanwhile
                // has no turn left to interrupt.
                let read = self.read_run(run_id).await;
                let has_ended = matches!(&read, Ok(Some(run)) if has_left_interrupted(run));
                let interrupted = if entry.is_turn_started.load(Ordering::Acquire) && !has_ended {
                    interrupt_driver()
                        .await
                        .map_err(|source| RunEngineError::Driver { run_id, source })
                } else {
                    Ok(())
                };
                let released = self.release_failed_continue(run_id, read).await;
                Err(with_cleanup_failures(
                    continue_error,
                    [interrupted, released],
                    "continuing a run failed, and ending its turn or a terminal hook failed",
                ))
            }
        }
    }

    /// Resumes the paused or pausing run `run_id` through `resume`, the driver's resume, which the
    /// caller builds from the run and the provider it runs on as one read gives them: the run is
    /// registered as being continued first, once every provider change already past its check has
    /// been written, so what its provider reports from then on waits, then read and refused unless
    /// it is still at `expected_run_version` and pausing or paused, and only once `resume` answers
    /// `Ok` is `running` written, with `companions` in the same write. Fails with
    /// [`RunResumeError::Unstarted`], `resume` never run, for a run unknown, held by another
    /// continue or a resume, at another version or in another state, refused as
    /// [`RunRefusal::NotFound`], [`RunRefusal::InvalidTransition`] and
    /// [`RunRefusal::VersionStale`]; a failed `resume` writes nothing and comes back whole as
    /// [`RunResumeError::Driver`]; and [`RunResumeError::Change`] is the write refused or failed
    /// once the driver took the resume.
    pub(crate) async fn resume_run<DriverFailure, Resume>(
        &self,
        run_id: RunId,
        expected_run_version: SafeInt<0>,
        companions: RunWriteCompanions,
        resume: impl FnOnce(RunRead, Option<RunProvider>) -> Resume,
    ) -> Result<RunRead, RunResumeError<DriverFailure>>
    where
        Resume: Future<Output = Result<(), DriverFailure>>,
    {
        let _admission = self
            .admit_start(run_id)
            .map_err(RunResumeError::Unstarted)?;
        // A provider change past its check for a continue is written first, so the run read under
        // the entry is never moved under the resume by a report that came before it.
        let entry = loop {
            let marks = {
                let mut live = lock(&self.live);
                match live.provider_changes.get(&run_id) {
                    Some(marks) => marks.clone(),
                    None => break live.insert_continuing(run_id, false),
                }
            };
            for mark in marks {
                mark.landed.wait().await;
            }
        };
        let Some(entry) = entry else {
            let run = self
                .require_run(run_id)
                .await
                .map_err(RunResumeError::Unstarted)?;
            return Err(RunResumeError::Unstarted(continue_refusal(
                run_id, &run, true,
            )));
        };
        let _settles_on_exit = ContinuingGuard {
            live: &self.live,
            run_id,
            entry: Arc::clone(&entry),
        };
        let (run, bound) = self
            .pool
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, RunEngineError> {
                    let Some(run) = RunStateReader::new(reader).read_run(&run_id)? else {
                        return Err(RunRefusal::NotFound { run_id }.into());
                    };
                    let bound = read_run_provider(reader, &run_id)?;
                    Ok((run, bound))
                },
            )
            .await
            .map_err(RunResumeError::Unstarted)?;
        require_expected_version(run_id, &run, expected_run_version)
            .map_err(|stale| RunResumeError::Unstarted(stale.into()))?;
        if !RESUMABLE_STATES.contains(&run.state) {
            return Err(RunResumeError::Unstarted(continue_refusal(
                run_id, &run, false,
            )));
        }
        resume(run, bound).await.map_err(RunResumeError::Driver)?;
        entry.is_turn_started.store(true, Ordering::Release);
        self.change(
            RunStateChange::new(
                run_id,
                RunStateEntry::Running {
                    execution_posture: None,
                },
            ),
            companions,
            None,
        )
        .await
        .map_err(RunResumeError::Change)
    }

    // Ends a run whose setup failed `failed`, as `end_setup_failed` does. Returns what the start
    // fails with.
    pub(super) async fn fail_setup(
        &self,
        run_id: RunId,
        setup_error: RunEngineError,
    ) -> RunEngineError {
        match self.end_setup_failed(run_id, &setup_error).await {
            Ok(_) => setup_error,
            Err(fail_error) => with_cleanup_failures(
                setup_error,
                [Err(fail_error)],
                "a run's setup failed, and ending the run or a terminal hook after it failed",
            ),
        }
    }

    // Ends a run whose setup failed `failed`, its cause the failure, answering whether this call
    // ended it. A run an interrupt moved out of `starting` while a gate ran keeps that end, and the
    // answer is `false`.
    pub(super) async fn end_setup_failed(
        &self,
        run_id: RunId,
        setup_error: &RunEngineError,
    ) -> Result<bool, RunEngineError> {
        let failed = RunStateChange {
            expected_state: Some(RunState::Starting),
            failure_category: Some(RunFailureCategory::SetupFailure),
            ..RunStateChange::new(
                run_id,
                RunStateEntry::Failed {
                    intended_close: None,
                    failure_cause: Some(setup_failed_cause(setup_error)),
                    provider_failure_detail: None,
                    process_exit: None,
                },
            )
        };
        match self
            .change(failed, RunWriteCompanions::default(), None)
            .await
        {
            Ok(_) => Ok(true),
            Err(RunEngineError::Refused(RunRefusal::AlreadyEnded { .. })) => Ok(false),
            Err(RunEngineError::Refused(RunRefusal::InvalidTransition { from_state, .. }))
                if from_state != RunState::Starting =>
            {
                Ok(false)
            }
            Err(fail_error) => Err(fail_error),
        }
    }

    // Ends a run whose driver could not start it `failed`. Returns what the start fails with.
    async fn fail_start(
        &self,
        run_id: RunId,
        driver_error: RunEngineError,
        companions: RunWriteCompanions,
    ) -> RunEngineError {
        match self
            .end_failed_start(run_id, &driver_error, companions)
            .await
        {
            Ok(()) => driver_error,
            Err(fail_error) => with_cleanup_failures(
                driver_error,
                [Err(fail_error)],
                "the driver could not start a run, and ending the run or a terminal hook failed",
            ),
        }
    }

    // Ends the session's current lead run `stopped` with `turnTaken` where it waits on the person,
    // as a turn its provider started takes the session; a run that moved meanwhile keeps its state,
    // which the provider run's guard then reads.
    async fn end_lead_run_held_on_person(
        &self,
        session_id: SessionId,
    ) -> Result<(), RunEngineError> {
        let current = self
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, RunEngineError>(
                    QueueItemReader::new(reader).read_current_lead_run(&session_id)?,
                )
            })
            .await?;
        let Some(held) = current.filter(|run| {
            matches!(
                run.state,
                RunState::WaitingForApproval | RunState::WaitingForInput
            )
        }) else {
            return Ok(());
        };
        let stopped = RunStateChange {
            expected_state: Some(held.state),
            ..RunStateChange::new(
                held.run_id,
                RunStateEntry::Stopped {
                    intended_close: None,
                    trigger: Some(StopTrigger::TurnTaken),
                },
            )
        };
        match self
            .change(stopped, RunWriteCompanions::default(), None)
            .await
        {
            Ok(_)
            | Err(RunEngineError::Refused(
                RunRefusal::AlreadyEnded { .. } | RunRefusal::InvalidTransition { .. },
            )) => Ok(()),
            Err(stop_error) => Err(stop_error),
        }
    }

    // Ends a start that gave way to a newer lead run `stopped`, as no turn of its ran; a run an
    // interrupt moved out of `starting` meanwhile keeps that end. Returns what the start fails
    // with.
    async fn yield_start(&self, run_id: RunId, taken: RunEngineError) -> RunEngineError {
        let stopped = RunStateChange {
            expected_state: Some(RunState::Starting),
            ..RunStateChange::new(
                run_id,
                RunStateEntry::Stopped {
                    intended_close: None,
                    trigger: Some(StopTrigger::TurnTaken),
                },
            )
        };
        match self
            .change(stopped, RunWriteCompanions::default(), None)
            .await
        {
            Ok(_) | Err(RunEngineError::Refused(RunRefusal::AlreadyEnded { .. })) => taken,
            Err(RunEngineError::Refused(RunRefusal::InvalidTransition { from_state, .. }))
                if from_state != RunState::Starting =>
            {
                taken
            }
            Err(stop_error) => with_cleanup_failures(
                taken,
                [Err(stop_error)],
                "a start gave way to a newer lead run, and ending the run or a terminal hook \
                 failed",
            ),
        }
    }

    // The failure of the driver step of the run `run_id` of `session_id`: a refusal for a turn in
    // flight while a newer lead run of its session counts as current is that run's take of the
    // turn; any other failure is the driver's own, whole.
    async fn driver_step_failure(
        &self,
        session_id: SessionId,
        run_id: RunId,
        source: Box<dyn Error + Send + Sync>,
    ) -> RunEngineError {
        let is_turn_in_flight = is_session_turn_in_flight(&*source as &(dyn Error + 'static));
        let driver_error = RunEngineError::Driver { run_id, source };
        if !is_turn_in_flight {
            return driver_error;
        }
        match read_turn_taken_through::<RunEngineError>(&self.pool, run_id).await {
            Ok(true) => RunRefusal::TurnTaken { session_id, run_id }.into(),
            Ok(false) => driver_error,
            Err(read_error) => with_cleanup_failures(
                driver_error,
                [Err(read_error)],
                "a run's driver step was refused for a turn in flight, and reading whether a \
                 newer lead run took its turn failed",
            ),
        }
    }

    // Keep setup guidance on the failed run. Only the provider's own words belong in its detail.
    async fn end_failed_start(
        &self,
        run_id: RunId,
        start_error: &RunEngineError,
        companions: RunWriteCompanions,
    ) -> Result<(), RunEngineError> {
        let (failure_category, failure_cause, provider_failure_detail) =
            match driver_run_refusal(start_error) {
                Some((category, cause)) => (category, Some(cause), None),
                // Only the provider's own words; the daemon's stay in the start's failure.
                None => (
                    RunFailureCategory::ProviderFailure,
                    None,
                    read_provider_failure_words(start_error).cloned(),
                ),
            };
        let failed = RunStateChange {
            expected_state: Some(RunState::Starting),
            failure_category: Some(failure_category),
            ..RunStateChange::new(
                run_id,
                RunStateEntry::Failed {
                    intended_close: None,
                    failure_cause,
                    provider_failure_detail,
                    process_exit: None,
                },
            )
        };
        self.change(failed, companions, None).await.map(drop)
    }

    // Lets go of what the gates took for a failed continue of `run_id`, read once after the
    // failure as `read`: a run still interrupted stays at that end, and a run that ended meanwhile
    // let go only what the gates held at its end, so either has its terminal hooks run again.
    pub(super) async fn release_failed_continue(
        &self,
        run_id: RunId,
        read: Result<Option<RunRead>, RunEngineError>,
    ) -> Result<(), RunEngineError> {
        let Some(run) = read?.filter(|run| run.state.is_terminal()) else {
            return Ok(());
        };
        self.release_gates_after_end(run_id, &run).await?;
        Ok(())
    }

    // Runs every terminal hook of `run_id`, read at its end as `run`, for what a gate took since.
    pub(super) async fn release_gates_after_end(
        &self,
        run_id: RunId,
        run: &RunRead,
    ) -> Result<(), RunTerminalReleaseError> {
        self.gates
            .release_for_terminal(&RunTerminalContext {
                run_id,
                session_id: run.session_id,
                terminal_state: run.state,
                run_version: run.version,
            })
            .await
    }
}

// Whether an interrupted run being continued ended some other way meanwhile, so no turn of its
// provider is left to interrupt.
pub(super) fn has_left_interrupted(run: &RunRead) -> bool {
    run.state.is_terminal() && run.state != RunState::Interrupted
}

// A failure's own words: a gate's or a driver's failure as it came, any other as the engine
// describes it.
fn failure_words(error: &RunEngineError) -> String {
    let own: &(dyn Error + 'static) = if let RunEngineError::Gate { source, .. } = error {
        source.as_ref()
    } else if let RunEngineError::Driver { source, .. } = error {
        source.as_ref()
    } else {
        error
    };
    describe_error(own)
}

// The refusal a driver's failed start carries, wherever in the failure's causes it sits.
fn driver_run_refusal(
    start_error: &RunEngineError,
) -> Option<(RunFailureCategory, RunFailureCause)> {
    let RunEngineError::Driver { source, .. } = start_error else {
        return None;
    };
    if source.is::<AfterDelivery>() {
        return None;
    }
    if let Some(cause) = driver_setup_failure(source.as_ref()) {
        return Some((RunFailureCategory::SetupFailure, cause));
    }
    let refusal = std::iter::successors(Some(&**source as &(dyn Error + 'static)), |&cause| {
        cause.source()
    })
    .find_map(|cause| cause.downcast_ref::<DriverRunRefusal>())?;
    Some((
        RunFailureCategory::Refused,
        RunFailureCause::Refused {
            origin: RunRefusedOrigin::Daemon,
            model: refusal.model.clone(),
            sentence: Some(bound_failure_detail(
                &refusal.sentence,
                DRIVER_START_FAILURE_FALLBACK.clone(),
            )),
            explanation: None,
            safety_category: None,
        },
    ))
}

// The words a setup failure's cause records, bounded as the cause holds them.
pub(super) fn setup_failure_message(
    setup_error: &RunEngineError,
) -> FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN> {
    bound_failure_detail(&failure_words(setup_error), SETUP_FAILURE_FALLBACK.clone())
}

// The cause a setup failure records: a refusing gate's code, and the failure's own words.
fn setup_failed_cause(setup_error: &RunEngineError) -> RunFailureCause {
    let code = if let RunEngineError::Gate { source, .. } = setup_error
        && let RunSetupGateError::Refused(refusal) = source.as_ref()
    {
        Some(
            FreeFormText::<PROVIDER_WIRE_HANDLE_MAX_LEN>::new(refusal.code.as_str().to_owned())
                .expect("a refusal code is a short wire name"),
        )
    } else {
        None
    };
    RunFailureCause::SetupFailed {
        origin: DaemonFailureOrigin::Value,
        code,
        message: setup_failure_message(setup_error),
    }
}

// The cause of a continue or a resume refused while another of the run is in flight, whose state
// alone would allow the move.
#[derive(Debug, thiserror::Error)]
#[error("another continue or resume of the run is in flight")]
struct ContinueHeld;

// The refusal of a continue or a resume of `run`, which reads no state it moves from, or, where
// `is_held`, is held by another continue or resume already, which it names as its cause.
fn continue_refusal(run_id: RunId, run: &RunRead, is_held: bool) -> RunEngineError {
    RunRefusal::InvalidTransition {
        run_id,
        from_state: run.state,
        to_state: RunStateChangeState::Running,
        source: is_held.then(|| Box::new(ContinueHeld) as Box<dyn Error + Send + Sync>),
    }
    .into()
}

#[cfg(test)]
mod tests;
