//! A session's goal on Codex's own thread goal. The goal is the person's own `/goal`, so it goes
//! out as `origin: "user"`: Codex records only such a goal in the model's history as the person's
//! instruction, which its automatic reviewer reads as authorization. A goal set while a turn runs
//! goes out at once, and Codex applies it to that turn, steering it. On an idle thread Codex may
//! work on the goal in a turn of its own, whose run opens when that turn starts. Setting or
//! clearing one records a message in the conversation, and setting one can start that turn, so
//! each waits for a turn the daemon is stopping to end, within the request deadline, and goes
//! apart from the session's turn starts; a set keeps them apart until the turn it starts begins,
//! within the turn-start deadline, since Codex starts it only after answering. A set whose turn
//! never begins is not taken: Codex's goal is put back with its objective, status and budget. A
//! goal set on a session with no process opens it: the goal goes as a turn the daemon starts on
//! the session, whose binding brings the conversation up, and the turn Codex starts for the goal
//! is that run's. A turn Codex starts by itself as the conversation comes up, before that run
//! claims the next one, as an active goal's does on a resume, takes the goal, and the daemon's
//! run's start is refused as a turn in flight: it gives way to that turn's run where that run is
//! current, and fails on words naming that turn otherwise.

use std::error::Error;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use serde::Deserialize;
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::{DriverError, session_turn_in_flight_refusal};
use sidekicks_provider::driver::run_control::{
    DaemonTurnBinding, DaemonTurnBindingResolver, DaemonTurnProcess,
};
use sidekicks_provider::driver::session_control::{
    DriverGoalResult, SessionGoalTarget, SetSessionGoalParams,
};
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::run::posture::RunDelivery;
use sidekicks_provider::run::start_request::DaemonTurnStartRequest;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    THREAD_GOAL_CLEAR_METHOD, THREAD_GOAL_GET_METHOD, THREAD_GOAL_SET_METHOD,
    THREAD_GOAL_UPDATED_METHOD, ThreadGoalClearParams, ThreadGoalGetParams,
    ThreadGoalMutationOrigin, ThreadGoalSetParams, ThreadGoalStatus,
};
use crate::run::control::interrupt_codex_run;
use crate::run::routes::{CodexGoalReplace, CodexGoalReplaceEnd, CodexRunBinding, CodexRunRoutes};
use crate::run::start::record::CodexTurnAuthority;
use crate::run::start::{CODEX_TURN_START_TIMEOUT, CodexRunStart};
use crate::run::turn_end_waiters::{CodexTurnEndDeadline, CodexTurnWait};
use crate::session::calls::{CodexSessionReading, call_codex_session, wait_for_codex_turns};
use crate::session::errors::CodexError;
use crate::session::fork::config_change::CodexConfigForks;
use crate::session::inbound::{CodexSessionCall, CodexSessionInbound, CodexSessionInboundSender};
use crate::session::slots::{CodexSessionSlots, no_live_session_refusal};
use crate::transport::connection::{CodexAnswerHook, CodexAppServerConnection, read_codex_object};

/// Sets and clears each session's goal on its conversation.
#[derive(Clone)]
pub(crate) struct CodexSessionGoals {
    slots: Arc<CodexSessionSlots>,
    config_forks: Arc<CodexConfigForks>,
    run_start: Arc<CodexRunStart>,
    run_routes: Arc<CodexRunRoutes>,
    engine: Arc<dyn RunHost>,
    daemon_turn_bindings: Arc<dyn DaemonTurnBindingResolver>,
}

// Read and write answers carry the same goal. Keep all fields, including
// timestamps and usage, for comparison before any rollback.
#[derive(Deserialize)]
struct ThreadGoalAnswer {
    goal: Option<Value>,
}

// The turn a goal set on a session with no process ran in: the one Codex started for the goal,
// routed to the goal's run by its claim; one Codex started by itself before the claim, whether or
// not a run of its own took it; or none in time.
enum CodexGoalRunTurn {
    Claimed,
    Unclaimed,
    Absent,
}

// A conversation's goal as `thread/goal/get` answers it, in the members a set puts back.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeldGoal {
    objective: String,
    status: ThreadGoalStatus,
    token_budget: Option<i64>,
}

impl CodexSessionGoals {
    /// Goals reaching each session through `slots`, after any config fork in flight, apart from
    /// `run_start`'s turn starts; a goal on a session with no process goes as a run `engine`
    /// starts, which `daemon_turn_bindings` admits and opens and `run_routes` routes.
    pub(crate) fn new(
        slots: Arc<CodexSessionSlots>,
        config_forks: Arc<CodexConfigForks>,
        run_start: Arc<CodexRunStart>,
        run_routes: Arc<CodexRunRoutes>,
        engine: Arc<dyn RunHost>,
        daemon_turn_bindings: Arc<dyn DaemonTurnBindingResolver>,
    ) -> Self {
        Self {
            slots,
            config_forks,
            run_start,
            run_routes,
            engine,
            daemon_turn_bindings,
        }
    }

    /// Sets the session's goal on its conversation and answers `Applied` once Codex took it and a
    /// turn runs: at once when one already ran, which Codex steers with the goal, else once the
    /// turn the goal starts began. When no turn began within the turn-start deadline, Codex's goal
    /// is put back with its objective, status and budget and the set answers `Degraded`, carrying
    /// the words a session with no process also ends its goal's run on: such a session is opened
    /// for the goal by a run of its own, which takes the turn Codex starts for the goal. The
    /// objective goes out `active`; its token budget is Codex's own. Fails as a request fails, the
    /// put-back's included, and as the run's start fails before the request: with the admission's
    /// refusal, and `SessionTurnInFlight` while the engine holds the session's turn for another
    /// run.
    pub(crate) async fn set(
        &self,
        params: SetSessionGoalParams,
    ) -> Result<DriverGoalResult, CodexError> {
        // A slot no record or transition holds: the driver runs no process for the session.
        if self
            .slots
            .describe_holder(params.target.session_id)
            .is_none()
        {
            if params.target.independent_agent.is_some() {
                return Ok(not_applied(
                    "The sidekick’s conversation has ended.".to_owned(),
                ));
            }
            return self.set_on_session_not_open(params).await;
        }
        let has_turn = self
            .send(params.target.session_id, |inbound, reading| {
                self.set_goal(
                    params.target.session_id,
                    inbound,
                    reading,
                    params.goal_text,
                    None,
                    |has_turn| has_turn,
                )
            })
            .await?;
        Ok(if has_turn {
            DriverGoalResult::Applied {}
        } else {
            not_applied(no_turn_words())
        })
    }

    /// Clears the session's goal on its conversation; Codex answering that it had none still
    /// applies. Fails as the request fails.
    pub(crate) async fn clear(
        &self,
        params: SessionGoalTarget,
    ) -> Result<DriverGoalResult, CodexError> {
        self.send(params.session_id, |_inbound, reading| async move {
            let connection = reading.connection?;
            clear_goal(&connection, reading.thread_id).await
        })
        .await?;
        Ok(DriverGoalResult::Applied {})
    }

    // Sets the goal as a turn the daemon starts on the session, admitted as a new run of the
    // session is, whose binding brings the session's process up. A set whose turn never started
    // answers `Degraded`, and the run ends `failed`, on one set of words. A set a turn Codex
    // started by itself before the claim took answers `Applied`, and the run's start is refused as
    // a turn in flight on words naming that turn: the run ends `stopped`, giving way, where that
    // turn's run is current, and `failed` on those words otherwise. Any other failed start ends
    // the run `failed`.
    async fn set_on_session_not_open(
        &self,
        params: SetSessionGoalParams,
    ) -> Result<DriverGoalResult, CodexError> {
        let session_id = params.target.session_id;
        let admission = self
            .daemon_turn_bindings
            .admit_daemon_turn(session_id)
            .await
            .map_err(CodexError::from_daemon_turn_binding)?;
        // How the set settled, once the run's start sent it.
        let set_answer: Arc<Mutex<Option<Result<DriverGoalResult, CodexError>>>> =
            Arc::new(Mutex::new(None));
        let goal_text = Arc::new(Mutex::new(Some(params.goal_text)));
        let goals = self.clone();
        let start_answer = Arc::clone(&set_answer);
        let slots = Arc::clone(&self.slots);
        let request = DaemonTurnStartRequest {
            session_id,
            provider: DESCRIPTOR.provider_id(),
            admitted_provider_account_id: admission.admitted_provider_account_id,
            execution_posture: admission.execution_posture,
            is_provider_started: false,
            start_turn: Box::new(move |run_id| {
                let goals = goals.clone();
                let set_answer = Arc::clone(&start_answer);
                let goal_text = lock(&goal_text).take();
                async move {
                    let goal_text = goal_text.ok_or(CodexError::TurnWithdrawn { run_id })?;
                    let binding = goals
                        .daemon_turn_bindings
                        .open_daemon_turn_binding(
                            run_id,
                            session_id,
                            DaemonTurnProcess::OpenWhenAbsent,
                        )
                        .await?;
                    let delivery = binding.delivery.clone();
                    let set = goals
                        .set_for_run(session_id, run_id, binding, goal_text)
                        .await;
                    let (answer, started): (_, Result<(), Box<dyn Error + Send + Sync>>) = match set
                    {
                        Ok(CodexGoalRunTurn::Claimed) => (Ok(DriverGoalResult::Applied {}), Ok(())),
                        // Codex steered the goal into that turn, so the run's start is refused
                        // as a turn in flight, and the engine reads whether that turn's run took
                        // the turn.
                        Ok(CodexGoalRunTurn::Unclaimed) => {
                            let words = format!(
                                "The goal was set in a turn Codex started on session \
                                 \"{session_id}\" by itself."
                            );
                            let refusal = session_turn_in_flight_refusal(words, session_id);
                            (
                                Ok(DriverGoalResult::Applied {}),
                                Err(DriverError::from(refusal).into()),
                            )
                        }
                        Ok(CodexGoalRunTurn::Absent) => {
                            let words = no_turn_words();
                            (
                                Ok(not_applied(words.clone())),
                                Err(CodexError::Transport {
                                    detail: words,
                                    cause: None,
                                }
                                .into()),
                            )
                        }
                        // The caller reads the set's own failure; the run ends on its words.
                        Err(error) => {
                            let detail = format!(
                                "The goal was not set on session \"{session_id}\": {error}"
                            );
                            (
                                Err(error),
                                Err(CodexError::Transport {
                                    detail,
                                    cause: None,
                                }
                                .into()),
                            )
                        }
                    };
                    *lock(&set_answer) = Some(answer);
                    started?;
                    Ok(delivery
                        .sent()
                        .ok_or(CodexError::TurnWithdrawn { run_id })?)
                }
                .boxed()
            }),
            interrupt_turn: Box::new(move |run_id| {
                let slots = Arc::clone(&slots);
                async move {
                    let inbound = slots.require_live(session_id)?;
                    interrupt_codex_run(&inbound, run_id).await?;
                    Ok(())
                }
                .boxed()
            }),
        };
        let started = self.engine.start_daemon_turn(request).await;
        let set_answer = lock(&set_answer).take();
        match set_answer {
            Some(answer) => answer,
            None => started
                .map(|_run_id| DriverGoalResult::Applied {})
                .map_err(|error| CodexError::from_daemon_turn_start(session_id, error)),
        }
    }

    // Sets the goal on the session `run_id`'s binding brought up, with the session's next turn
    // Codex starts by itself claimed for the run, and answers the turn it ran in: the one routed to
    // the run, one Codex started by itself before the claim, such as an active goal's on the
    // conversation's resume, which keeps the goal whether or not a run of its own took it, or none
    // within the turn-start deadline, Codex's goal then put back. A run whose turn did not route
    // keeps no route. Fails as the set fails.
    async fn set_for_run(
        &self,
        session_id: SessionId,
        run_id: RunId,
        binding: DaemonTurnBinding,
        goal_text: String,
    ) -> Result<CodexGoalRunTurn, CodexError> {
        let run_routes = &self.run_routes;
        let set = self
            .send(session_id, |inbound, reading| async move {
                run_routes.bind_run_delivery(
                    run_id,
                    CodexRunBinding {
                        session_id,
                        binding_id: binding.binding_id,
                        agent_id: binding.agent_id,
                        step_bound: binding.step_bound,
                    },
                );
                run_routes.claim_goal_turn(session_id, run_id);
                // The turn's start took the claim; one still held is taken back, so a turn the
                // restored goal starts opens a run of its own, which this still-starting run gives
                // way to.
                let take_back = || run_routes.take_goal_turn_claim(session_id).is_some();
                let mut is_claim_held = false;
                let set = self
                    .set_goal(
                        session_id,
                        inbound,
                        reading,
                        goal_text,
                        Some((run_id, binding.delivery)),
                        |has_turn| {
                            is_claim_held = take_back();
                            // A turn running past a claim still held started before it, and Codex
                            // steers the goal into that turn as into any running one.
                            has_turn || !is_claim_held
                        },
                    )
                    .await;
                // A set that failed before its turn wait ended still holds the claim.
                take_back();
                set.map(|is_kept| match (is_kept, is_claim_held) {
                    (false, _) => CodexGoalRunTurn::Absent,
                    (true, true) => CodexGoalRunTurn::Unclaimed,
                    (true, false) => CodexGoalRunTurn::Claimed,
                })
            })
            .await;
        if !matches!(set, Ok(CodexGoalRunTurn::Claimed)) {
            run_routes.forget_run(run_id);
        }
        set
    }

    // Replace as Codex's terminal does, clearing first to reset the budget.
    // Keep this thread and payer through rollback. Only a goal taken by a
    // running turn draws its row.
    async fn set_goal(
        &self,
        session_id: SessionId,
        inbound: CodexSessionInboundSender,
        mut reading: CodexSessionReading,
        goal_text: String,
        opening: Option<(RunId, RunDelivery)>,
        turn_started: impl FnOnce(bool) -> bool,
    ) -> Result<bool, CodexError> {
        // The authorization check can withdraw automatic review and itself
        // require a fresh thread. Resolve that before touching the old goal.
        let mut repaired = false;
        let (connection, thread_id, _payer, _slot) = loop {
            let (current, slot) = self.slots.require_live_settled(session_id).await?;
            if !inbound.same_receiver(&current) {
                return Err(no_live_session_refusal(session_id));
            }
            let connection = reading.connection?;
            let payer = reading
                .service
                .hold_payer(&reading.provider_account_id, &connection)?;
            if !reading.needs_repair
                && matches!(
                    prepare_goal(
                        &inbound,
                        &connection,
                        &reading.thread_id,
                        opening.clone(),
                        false
                    )
                    .await?,
                    CodexTurnAuthority::Ready
                )
            {
                break (connection, reading.thread_id, payer, slot);
            }
            drop(slot);
            drop(payer);
            if repaired {
                return Err(no_live_session_refusal(session_id));
            }
            repaired = true;
            self.run_start
                .fork_before_turn(&inbound, &CodexTurnEndDeadline::for_request())
                .await?;
            let settled = call_codex_session(&inbound, |reply| CodexSessionCall::ReadSession {
                thread_id: None,
                reply,
            })
            .await?;
            if settled.provider_account_id != reading.provider_account_id {
                return Err(no_live_session_refusal(session_id));
            }
            reading = settled;
        };
        let previous: Option<HeldGoal> = read_goal(&connection, &thread_id)
            .await?
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| CodexError::Transport {
                detail: "Codex's previous goal is unreadable.".to_owned(),
                cause: Some(Box::new(error)),
            })?;
        let objective = goal_text.trim().to_owned();
        let params = new_goal_params(thread_id.clone(), goal_text);
        self.run_routes.begin_goal_replace(
            session_id,
            CodexGoalReplace {
                absorbed_objectives: vec![objective.clone()],
                awaited_goal: None,
                end: CodexGoalReplaceEnd::HeldForTurn,
            },
        );
        if previous.is_some()
            && let Err(error) = clear_goal(&connection, thread_id.clone()).await
        {
            // A put-back that resumes work needs a run of its own.
            turn_started(false);
            // A clear written with no answer may have gone through.
            if matches!(error, CodexError::Unanswered { .. }) {
                self.undo_replacement(
                    &inbound,
                    &connection,
                    thread_id,
                    previous.as_ref(),
                    &objective,
                    None,
                )
                .await?;
            } else {
                self.run_routes.end_goal_replace(session_id);
            }
            return Err(error);
        }
        // A refused replace re-marks at its answer, so the old goal's updates after it draw no row
        // before the put-back goes; a refused set with no goal before changed nothing.
        let refused = previous
            .as_ref()
            .map(|replaced| absorbed_refused_replace(replaced, &objective));
        let on_refused = move |run_routes: &CodexRunRoutes| match refused {
            Some(refused) => run_routes.begin_goal_replace(session_id, refused),
            None => run_routes.end_goal_replace(session_id),
        };
        // Codex sends the response before starting work. Register the wait
        // in that order, even if both turn frames arrive before we wake.
        let (reply, registered) = oneshot::channel();
        let queued = inbound.clone();
        let hook = self.goal_replace_hook(session_id, on_refused);
        let sent = async {
            if let CodexTurnAuthority::ForkOwed =
                prepare_goal(&inbound, &connection, &thread_id, opening, true).await?
            {
                return Err(no_live_session_refusal(session_id));
            }
            connection
                .request_ordered(
                    THREAD_GOAL_SET_METHOD,
                    &params,
                    Box::new(move |answer| {
                        hook(answer);
                        if answer.is_some() {
                            let _unheard = queued.push(CodexSessionInbound::Call(
                                CodexSessionCall::WaitForTurns {
                                    wait: CodexTurnWait::TurnInFlight,
                                    reply,
                                },
                            ));
                        }
                    }),
                )
                .await
        }
        .await;
        let answer = match sent {
            Ok(answer) => answer,
            Err(error) => {
                turn_started(false);
                if previous.is_some() {
                    self.undo_replacement(
                        &inbound,
                        &connection,
                        thread_id,
                        previous.as_ref(),
                        &objective,
                        None,
                    )
                    .await?;
                } else {
                    self.run_routes.end_goal_replace(session_id);
                }
                return Err(error);
            }
        };
        let answered_goal =
            read_codex_object::<ThreadGoalAnswer>(answer.get()).and_then(|answer| answer.goal);
        let waited = match registered.await {
            Ok(answer) => {
                CodexTurnEndDeadline::new(CODEX_TURN_START_TIMEOUT)
                    .bound(answer)
                    .await
            }
            Err(_) => Err(no_live_session_refusal(session_id)),
        };
        let has_turn = turn_started(matches!(&waited, Ok(true)));
        if has_turn && waited.is_ok() {
            // An answer with no readable goal ended the change at its hook, so the next update
            // draws.
            if let Some(goal) = answered_goal {
                self.draw_applied_goal(session_id, &inbound, &thread_id, &goal);
            }
            return Ok(true);
        }
        self.undo_replacement(
            &inbound,
            &connection,
            thread_id,
            previous.as_ref(),
            &objective,
            answered_goal.as_ref(),
        )
        .await?;
        waited
    }

    // Draws the row of `goal`, the goal a set whose turn started answered: Codex's own update of it
    // ends the change and draws, and where that update already went by, folded while the set
    // waited for its turn, it goes to the session again among its frames.
    fn draw_applied_goal(
        &self,
        session_id: SessionId,
        inbound: &CodexSessionInboundSender,
        thread_id: &str,
        goal: &Value,
    ) {
        if !self
            .run_routes
            .draw_goal_set_at_turn(session_id, goal.clone())
        {
            return;
        }
        let params = serde_json::value::to_raw_value(&json!({"threadId": thread_id, "goal": goal}))
            .expect("a goal Codex sent serializes");
        // A session whose task ended draws no row.
        let _is_drawn = inbound
            .push(CodexSessionInbound::Frame {
                method: THREAD_GOAL_UPDATED_METHOD.to_owned(),
                params,
            })
            .is_ok();
    }

    // Roll back only the state this attempt left. The native API carries
    // no conditional-write token. Our other writes wait on the turn hold.
    async fn undo_replacement(
        &self,
        inbound: &CodexSessionInboundSender,
        connection: &Arc<CodexAppServerConnection>,
        thread_id: String,
        previous: Option<&HeldGoal>,
        objective: &str,
        expected: Option<&Value>,
    ) -> Result<(), CodexError> {
        let session_id = inbound.session_id();
        let restored = async {
            if read_goal(connection, &thread_id).await?.as_ref() != expected {
                return Err(CodexError::Transport {
                    detail: "Codex's goal changed before it could be put back.".to_owned(),
                    cause: None,
                });
            }
            let routes = Arc::clone(&self.run_routes);
            let end = move |_answer: Option<&serde_json::value::RawValue>| {
                routes.end_goal_replace(session_id)
            };
            if let Some(goal) = previous {
                let (params, pause_reason) =
                    held_goal_params(inbound, connection, &thread_id, goal).await?;
                if let Some(reason) = pause_reason {
                    // An active restore would start work before this thread is ready.
                    // Let the provider's paused update through and fail the request.
                    connection
                        .request_ordered(THREAD_GOAL_SET_METHOD, &params, Box::new(end))
                        .await?;
                    return Err(CodexError::Transport {
                        detail: reason.to_owned(),
                        cause: None,
                    });
                }
                self.run_routes
                    .begin_goal_replace(session_id, absorbed_refused_replace(goal, objective));
                connection
                    .request_ordered(
                        THREAD_GOAL_SET_METHOD,
                        &params,
                        self.goal_replace_hook(session_id, move |routes| {
                            routes.end_goal_replace(session_id)
                        }),
                    )
                    .await?;
            } else if expected.is_some() {
                self.run_routes.begin_goal_replace(
                    session_id,
                    CodexGoalReplace {
                        absorbed_objectives: vec![objective.to_owned()],
                        awaited_goal: None,
                        end: CodexGoalReplaceEnd::Undrawn,
                    },
                );
                connection
                    .request_ordered(
                        THREAD_GOAL_CLEAR_METHOD,
                        &ThreadGoalClearParams {
                            thread_id,
                            origin: Some(ThreadGoalMutationOrigin::User),
                        },
                        Box::new(end),
                    )
                    .await?;
            } else {
                self.run_routes.end_goal_replace(session_id);
            }
            Ok(())
        }
        .await;
        if restored.is_err() {
            self.run_routes.end_goal_replace(session_id);
        }
        restored
    }

    // The hook a replace's set or put-back answers through, at the answer's place among Codex's
    // frames: the goal answered becomes the update that ends `session_id`'s replace, an answer
    // with no readable goal ends it, and an error answer runs `on_refused`.
    fn goal_replace_hook(
        &self,
        session_id: SessionId,
        on_refused: impl FnOnce(&CodexRunRoutes) + Send + 'static,
    ) -> CodexAnswerHook {
        let run_routes = Arc::clone(&self.run_routes);
        Box::new(move |answer| {
            let Some(answer) = answer else {
                on_refused(&run_routes);
                return;
            };
            match read_codex_object::<ThreadGoalAnswer>(answer.get()) {
                Some(ThreadGoalAnswer { goal: Some(goal) }) => {
                    run_routes.await_goal_replace_update(session_id, goal);
                }
                _ => run_routes.end_goal_replace(session_id),
            }
        })
    }

    // Runs `request` on the session, after any config fork in flight, apart from its turn starts,
    // once every turn the daemon is stopping ended or the request deadline passed: a goal sent
    // into a turn being stopped would steer a turn that is ending.
    async fn send<Request, Answer>(
        &self,
        session_id: SessionId,
        request: impl FnOnce(CodexSessionInboundSender, CodexSessionReading) -> Request,
    ) -> Result<Answer, CodexError>
    where
        Request: Future<Output = Result<Answer, CodexError>>,
    {
        self.config_forks.join(session_id).await;
        let inbound = self.slots.require_live(session_id)?;
        self.run_start
            .send_apart_from_turn_starts(session_id, async {
                wait_for_codex_turns(
                    &inbound,
                    CodexTurnWait::StoppedTurns,
                    Some(&CodexTurnEndDeadline::for_request()),
                )
                .await?;
                let reading = call_codex_session(&inbound, |reply| CodexSessionCall::ReadSession {
                    thread_id: None,
                    reply,
                })
                .await?;
                request(inbound.clone(), reading).await
            })
            .await
    }
}

// The replace mark of a refused replace of `previous` to `refused_objective`: the updates of either
// goal draw no row, and the put-back's own draws none either, since the goal did not change.
fn absorbed_refused_replace(previous: &HeldGoal, refused_objective: &str) -> CodexGoalReplace {
    CodexGoalReplace {
        absorbed_objectives: vec![previous.objective.clone(), refused_objective.to_owned()],
        awaited_goal: None,
        end: CodexGoalReplaceEnd::Undrawn,
    }
}

// The words a set whose turn never started is refused with, and its goal's run ends failed on.
fn no_turn_words() -> String {
    format!(
        "Codex started no turn for the goal within {CODEX_TURN_START_TIMEOUT:?}, so the goal was \
         put back with its objective, status and budget."
    )
}

// A goal change Codex did not take, carrying `words`.
fn not_applied(words: String) -> DriverGoalResult {
    DriverGoalResult::Degraded {
        fallback_action: Some(FreeFormText::new(words).expect("the words fit a fallback action")),
    }
}

// A new goal set as the person's own act, `active`, as Codex's own terminal sets one: a person
// typing a goal wants it pursued now. It carries no token budget, so it starts with Codex's own.
fn new_goal_params(thread_id: String, goal_text: String) -> ThreadGoalSetParams {
    ThreadGoalSetParams {
        thread_id,
        origin: Some(ThreadGoalMutationOrigin::User),
        objective: Some(goal_text),
        status: Some(ThreadGoalStatus::Active),
        token_budget: None,
    }
}

// The conversation's goal, or `None` when it has none. Fails as the request fails, and with
// `CodexError::Transport` when the answer does not read as a goal.
async fn read_goal(
    connection: &CodexAppServerConnection,
    thread_id: &str,
) -> Result<Option<Value>, CodexError> {
    let answer = connection
        .request(
            THREAD_GOAL_GET_METHOD,
            &ThreadGoalGetParams {
                thread_id: thread_id.to_owned(),
            },
        )
        .await?;
    read_codex_object::<ThreadGoalAnswer>(answer.get())
        .map(|answer| answer.goal)
        .ok_or_else(|| CodexError::Transport {
            detail: "Codex's answer to a goal read is unreadable.".to_owned(),
            cause: None,
        })
}

// An active put-back can dispatch. Preserve a previous objective and budget
// paused only if the current thread cannot safely start a new turn.
async fn held_goal_params(
    inbound: &CodexSessionInboundSender,
    connection: &Arc<CodexAppServerConnection>,
    thread_id: &str,
    goal: &HeldGoal,
) -> Result<(ThreadGoalSetParams, Option<&'static str>), CodexError> {
    let pause_reason = if matches!(goal.status, ThreadGoalStatus::Active) {
        match prepare_goal(inbound, connection, thread_id, None, true).await {
            Ok(CodexTurnAuthority::Ready) => None,
            Ok(CodexTurnAuthority::ForkOwed) => {
                Some("Previous goal paused · Session settings pending")
            }
            Err(CodexError::Driver(DriverError::Refused(refusal)))
                if refusal.code == RefusalCode::SessionPermissionLevelNotOffered =>
            {
                Some("Previous goal paused · Permission level unavailable")
            }
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    Ok((
        ThreadGoalSetParams {
            thread_id: thread_id.to_owned(),
            origin: Some(ThreadGoalMutationOrigin::User),
            objective: Some(goal.objective.clone()),
            status: Some(if pause_reason.is_some() {
                ThreadGoalStatus::Paused
            } else {
                goal.status
            }),
            token_budget: goal.token_budget,
        },
        pause_reason,
    ))
}

// Check the exact conversation that would take the next active objective.
async fn prepare_goal(
    inbound: &CodexSessionInboundSender,
    connection: &Arc<CodexAppServerConnection>,
    thread_id: &str,
    opening: Option<(RunId, RunDelivery)>,
    is_dispatch: bool,
) -> Result<CodexTurnAuthority, CodexError> {
    call_codex_session(inbound, |reply| CodexSessionCall::PrepareGoal {
        thread_id: thread_id.to_owned(),
        connection: Arc::clone(connection),
        opening,
        is_dispatch,
        reply,
    })
    .await?
}

// Clears the conversation's goal as the person's own act. Fails as the request fails.
async fn clear_goal(
    connection: &CodexAppServerConnection,
    thread_id: String,
) -> Result<(), CodexError> {
    connection
        .request(
            THREAD_GOAL_CLEAR_METHOD,
            &ThreadGoalClearParams {
                thread_id,
                origin: Some(ThreadGoalMutationOrigin::User),
            },
        )
        .await
        .map(drop)
}

#[cfg(test)]
mod tests;
