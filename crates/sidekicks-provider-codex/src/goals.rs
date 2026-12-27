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
//! is that run's. A turn Codex starts by itself before that run claims the next one takes the
//! goal, and the daemon's
//! run's start is refused as a turn in flight: it gives way to that turn's run where that run is
//! current, and fails on words naming that turn otherwise.

use std::error::Error;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::{DriverError, session_turn_in_flight_refusal};
use sidekicks_provider::driver::error_causes::active_goal_refusal;
use sidekicks_provider::driver::run_control::{
    DaemonTurnBinding, DaemonTurnBindingResolver, DaemonTurnProcess,
};
use sidekicks_provider::driver::session_control::{
    DriverGoalResult, SessionGoalAction, SessionGoalParams, SessionGoalTarget,
};
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::run::posture::RunDelivery;
use sidekicks_provider::run::start_request::DaemonTurnStartRequest;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;

pub(crate) use self::controls::ThreadGoalSetParams;
use self::controls::{ClearIntent, Command, GoalBudget, clear_goal};
use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    THREAD_GOAL_GET_METHOD, THREAD_GOAL_SET_METHOD, THREAD_GOAL_UPDATED_METHOD,
    ThreadGoalGetParams, ThreadGoalMutationOrigin, ThreadGoalStatus,
};
use crate::run::control::interrupt_codex_run;
use crate::run::routes::{CodexGoalReplace, CodexGoalReplaceEnd, CodexRunBinding, CodexRunRoutes};
use crate::run::start::record::CodexTurnAuthority;
use crate::run::start::{CODEX_TURN_START_TIMEOUT, CodexRunStart};
use crate::run::turn_end_waiters::{CodexTurnEndDeadline, CodexTurnWait};
use crate::session::calls::{CodexSessionReading, call_codex_session, wait_for_codex_turns};
use crate::session::errors::{CODEX_INVALID_REQUEST_CODE, CodexError, CodexUnansweredCause};
use crate::session::fork::config_change::CodexConfigForks;
use crate::session::inbound::{
    CodexNotification, CodexSessionCall, CodexSessionInbound, CodexSessionInboundSender,
};
use crate::session::slots::{CodexSessionSlots, no_live_session_refusal};
use crate::transport::connection::{
    CodexAppServerConnection, CodexRequests, read_codex_object, unreadable_reply,
};

mod controls;
mod edit;
mod files;

/// Reads and changes each session's goal on its conversation.
#[derive(Clone)]
pub(crate) struct CodexSessionGoals {
    slots: Arc<CodexSessionSlots>,
    config_forks: Arc<CodexConfigForks>,
    run_start: Arc<CodexRunStart>,
    run_routes: Arc<CodexRunRoutes>,
    engine: Arc<dyn RunHost>,
    daemon_turn_bindings: Arc<dyn DaemonTurnBindingResolver>,
}

// A missing goal is not the explicit null that confirms an empty thread.
#[derive(Deserialize)]
struct ThreadGoalAnswer {
    goal: Value,
}

// A cold goal can claim its turn, encounter a turn already started, or time out.
enum CodexGoalRunTurn {
    Claimed,
    Unclaimed,
    Absent,
}

/// Codex returns the same goal in its receipts and updates. Include usage and timestamps
/// in comparisons before rollback and delivery, ignoring unknown protocol extensions.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HeldGoal {
    thread_id: String,
    objective: FreeFormText<{ usize::MAX }>,
    status: ThreadGoalStatus,
    token_budget: Option<i64>,
    tokens_used: i64,
    time_used_seconds: i64,
    created_at: i64,
    updated_at: i64,
}

impl HeldGoal {
    /// A nullable budget must still be present. Reject a goal from another thread.
    pub(crate) fn read(raw: &Value, thread_id: &str) -> Option<Self> {
        raw.get("tokenBudget")?;
        let goal = Self::deserialize(raw).ok()?;
        (goal.thread_id == thread_id
            && goal.token_budget.is_none_or(|limit| limit > 0)
            && goal.tokens_used >= 0
            && goal.time_used_seconds >= 0)
            .then_some(goal)
    }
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

    /// Runs one addressed command. A new objective can open the lead's first conversation.
    /// All other commands need the original thread and fail when it is unavailable.
    pub(crate) async fn run(
        &self,
        params: SessionGoalParams,
    ) -> Result<DriverGoalResult, CodexError> {
        let SessionGoalParams { target, action } = params;
        let command = match action.resolve_status() {
            SessionGoalAction::Set {
                text,
                is_saved: false,
            } if text.trim().eq_ignore_ascii_case("edit") => Command::Edit(None),
            SessionGoalAction::Edit(edit) => Command::Edit(Some(edit)),
            SessionGoalAction::Set {
                text,
                is_saved: false,
            } if text.trim().eq_ignore_ascii_case("clear") => Command::Clear,
            SessionGoalAction::Set { text, .. } => return self.set(target, text).await,
            SessionGoalAction::Clear => Command::Clear,
            // The driver checks a pause against the binding selected before the queue wait.
            SessionGoalAction::PauseSelected { .. } => {
                return Err(no_live_session_refusal(target.session_id));
            }
            SessionGoalAction::Control(control) => Command::Control(control),
        };
        self.control(target, command, None).await
    }

    // A new objective has to reach a running turn. If its turn never starts, restore
    // the previous objective, status and budget before reporting the failure.
    async fn set(
        &self,
        target: SessionGoalTarget,
        goal_text: String,
    ) -> Result<DriverGoalResult, CodexError> {
        // A slot no record or transition holds: the driver runs no process for the session.
        if self.slots.describe_holder(target.session_id).is_none() {
            if target.independent_agent.is_some() {
                return Ok(not_applied(
                    "The Sidekick’s conversation has ended.".to_owned(),
                ));
            }
            return self
                .set_on_session_not_open(target.session_id, goal_text)
                .await;
        }
        let has_turn = self
            .send(target.session_id, |inbound, reading| {
                self.set_goal(
                    target.session_id,
                    inbound,
                    reading,
                    goal_text,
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

    // Sets the goal as a turn the daemon starts on the session, admitted as a new run of the
    // session is, whose binding brings the session's process up. A set whose turn never started
    // answers `Degraded`, and the run ends `failed`, on one set of words. A set a turn Codex
    // started by itself before the claim took answers `Applied`, and the run's start is refused as
    // a turn in flight on words naming that turn: the run ends `stopped`, giving way, where that
    // turn's run is current, and `failed` on those words otherwise. Any other failed start ends
    // the run `failed`.
    async fn set_on_session_not_open(
        &self,
        session_id: SessionId,
        goal_text: String,
    ) -> Result<DriverGoalResult, CodexError> {
        let admission = self
            .daemon_turn_bindings
            .admit_daemon_turn(session_id)
            .await
            .map_err(CodexError::from_daemon_turn_binding)?;
        // How the set settled, once the run's start sent it.
        let set_answer: Arc<Mutex<Option<Result<DriverGoalResult, CodexError>>>> =
            Arc::new(Mutex::new(None));
        let goal_text = Arc::new(Mutex::new(Some(goal_text)));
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
                                "The goal could not be confirmed on session \"{session_id}\": {error}"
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
        controls::require_goal_tools(&connection, &thread_id).await?;
        let (objective, file) = files::prepare(
            &reading.service,
            &reading.provider_account_id,
            &connection,
            &goal_text,
        )
        .await?;
        let previous = match read_goal(&connection, &thread_id).await {
            Ok(goal) => goal,
            Err(error) => {
                if let Some(file) = file {
                    file.discard().await;
                }
                return Err(error);
            }
        };
        let params = new_goal_params(thread_id.clone(), objective.clone());
        self.run_routes.begin_goal_replace(
            session_id,
            CodexGoalReplace {
                absorbed_objectives: vec![objective.clone()],
                awaited_goal: None,
                end: CodexGoalReplaceEnd::HeldForTurn,
            },
        );
        if previous.is_some()
            && let Err(error) =
                clear_goal(&connection, thread_id.clone(), ClearIntent::Replace).await
        {
            if let Some(file) = file {
                file.discard().await;
            }
            // A put-back that resumes work needs a run of its own.
            turn_started(false);
            // A clear written with no answer may have gone through.
            if matches!(error, CodexError::Unanswered { .. }) {
                let paused = self
                    .undo_replacement(
                        &inbound,
                        &connection,
                        thread_id,
                        previous.as_ref(),
                        &objective,
                        None,
                    )
                    .await?;
                return Err(controls::restored_error(error, paused));
            }
            self.run_routes.end_goal_replace(session_id);
            return Err(error);
        }
        // A refused replace re-marks at its answer, so the old goal's updates after it draw no row
        // before the put-back goes; a refused set with no goal before changed nothing.
        let refused = previous
            .as_ref()
            .map(|replaced| absorbed_refused_replace(replaced, &objective));
        // Codex sends the response before starting work. Register the wait
        // in that order, even if both turn frames arrive before we wake.
        let (reply, registered) = oneshot::channel();
        let queued = inbound.clone();
        let hook = self.goal_replace_hook(session_id, &params, refused);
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
                if let Some(file) = file
                    && !matches!(error, CodexError::Unanswered { .. })
                {
                    file.discard().await;
                }
                if previous.is_some() {
                    let paused = self
                        .undo_replacement(
                            &inbound,
                            &connection,
                            thread_id,
                            previous.as_ref(),
                            &objective,
                            None,
                        )
                        .await?;
                    return Err(controls::restored_error(error, paused));
                }
                self.run_routes.end_goal_replace(session_id);
                return Err(error);
            }
        };
        let answered_goal = controls::confirmed_goal(&params, &answer);
        let waited = match registered.await {
            Ok(answer) => {
                CodexTurnEndDeadline::new(CODEX_TURN_START_TIMEOUT)
                    .bound(answer)
                    .await
            }
            Err(_) => Err(no_live_session_refusal(session_id)),
        };
        let has_turn = turn_started(matches!(&waited, Ok(true)));
        let Some(answered_goal) = answered_goal else {
            // A turn alone cannot confirm which objective the provider took. A same-thread
            // read can confirm the requested objective, never authorize rollback of a
            // different client's change. The original updates are already visible.
            if has_turn
                && waited.is_ok()
                && self.confirm_by_read(&inbound, &connection, &params).await?
            {
                return Ok(true);
            }
            return Err(CodexError::Unanswered {
                method: THREAD_GOAL_SET_METHOD.to_owned(),
                cause: CodexUnansweredCause::InvalidReply,
            });
        };
        if has_turn && waited.is_ok() {
            self.draw_applied_goal(session_id, &inbound, &thread_id, &answered_goal);
            return Ok(true);
        }
        let paused = self
            .undo_replacement(
                &inbound,
                &connection,
                thread_id,
                previous.as_ref(),
                &objective,
                Some(&answered_goal),
            )
            .await?;
        if let Some(file) = file {
            file.discard().await;
        }
        match (waited, paused) {
            (Err(error), _) if previous.is_some() => Err(controls::restored_error(error, paused)),
            (Ok(_), Some(reason)) => Err(controls::goal_refused(reason)),
            (other, _) => other,
        }
    }

    // Draws the row of `goal`, the goal a set whose turn started answered: Codex's own update of it
    // ends the change and draws, and where that update already went by, folded while the set
    // waited for its turn, it goes to the session again among its frames.
    fn draw_applied_goal(
        &self,
        session_id: SessionId,
        inbound: &CodexSessionInboundSender,
        thread_id: &str,
        goal: &HeldGoal,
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
            .push(CodexSessionInbound::Frame(
                CodexNotification::without_limit(THREAD_GOAL_UPDATED_METHOD.to_owned(), params),
            ))
            .is_ok();
    }

    // Roll back only the state this attempt left. The native API carries
    // no conditional-write token. Our other writes wait on the turn hold.
    // Return the reason when the previous goal could only be put back paused.
    async fn undo_replacement(
        &self,
        inbound: &CodexSessionInboundSender,
        connection: &Arc<CodexAppServerConnection>,
        thread_id: String,
        previous: Option<&HeldGoal>,
        objective: &str,
        expected: Option<&HeldGoal>,
    ) -> Result<Option<&'static str>, CodexError> {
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
                    let answer = connection
                        .request_ordered(THREAD_GOAL_SET_METHOD, &params, Box::new(end))
                        .await;
                    self.verify_restore(inbound, connection, &params, answer)
                        .await?;
                    return Ok(Some(reason));
                }
                self.run_routes
                    .begin_goal_replace(session_id, absorbed_refused_replace(goal, objective));
                let answer = connection
                    .request_ordered(
                        THREAD_GOAL_SET_METHOD,
                        &params,
                        self.goal_replace_hook(session_id, &params, None),
                    )
                    .await;
                self.verify_restore(inbound, connection, &params, answer)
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
                clear_goal(
                    connection,
                    thread_id,
                    ClearIntent::Remove(Some(Box::new(end))),
                )
                .await?;
            } else {
                self.run_routes.end_goal_replace(session_id);
            }
            Ok(None)
        }
        .await;
        if restored.is_err() {
            self.run_routes.end_goal_replace(session_id);
        }
        restored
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
        absorbed_objectives: vec![
            previous.objective.as_str().to_owned(),
            refused_objective.to_owned(),
        ],
        awaited_goal: None,
        end: CodexGoalReplaceEnd::Undrawn,
    }
}

// The words a set whose turn never started is refused with, and its goal's run ends failed on.
fn no_turn_words() -> String {
    format!(
        "Codex started no turn within {CODEX_TURN_START_TIMEOUT:?} · Goal change undone · Usage may have reset"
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
        origin: ThreadGoalMutationOrigin::User,
        objective: Some(goal_text),
        status: ThreadGoalStatus::Active,
        token_budget: GoalBudget::Default,
    }
}

/// Goal state that permits a managed resume without a spontaneous turn.
pub(crate) enum ResumeGoals {
    /// The service can read goals and confirmed no active goal.
    Inactive,
    /// This service cannot read goals. Keep them disabled on this request as well.
    Disabled,
}

/// Even a loaded idle thread can be reloaded from disk by `thread/resume`. Codex can
/// continue its active goal before a settings update could select this session's relay.
/// Check while holding the conversation and payer. Only the person may pause a goal.
pub(crate) async fn check_goal_before_resume(
    connection: &CodexAppServerConnection,
    thread_id: &str,
) -> Result<ResumeGoals, CodexError> {
    match read_goal(connection, thread_id).await {
        Ok(Some(goal)) if goal.status == ThreadGoalStatus::Active => {
            Err(CodexError::Driver(active_goal_refusal(&DESCRIPTOR)))
        }
        Ok(_) => Ok(ResumeGoals::Inactive),
        // The service checks its own switch. Keep this request disabled too:
        // otherwise a project layer could enable a goal the service cannot read.
        Err(CodexError::ProviderRequest {
            code: CODEX_INVALID_REQUEST_CODE,
            method,
            message,
            ..
        }) if method == THREAD_GOAL_GET_METHOD && message == "goals feature is disabled" => {
            Ok(ResumeGoals::Disabled)
        }
        Err(error) => Err(error),
    }
}

// The conversation's goal, or `None` when it has none. Fails as the request fails, and with
// `CodexError::Transport` when the answer does not read as a goal.
async fn read_goal<'a>(
    connection: impl Into<CodexRequests<'a>>,
    thread_id: &str,
) -> Result<Option<HeldGoal>, CodexError> {
    let answer = connection
        .into()
        .request(
            THREAD_GOAL_GET_METHOD,
            &ThreadGoalGetParams {
                thread_id: thread_id.to_owned(),
            },
        )
        .await?;
    let unreadable = || unreadable_reply(THREAD_GOAL_GET_METHOD);
    let raw = read_codex_object::<ThreadGoalAnswer>(answer.get())
        .ok_or_else(unreadable)?
        .goal;
    if raw.is_null() {
        return Ok(None);
    }
    HeldGoal::read(&raw, thread_id)
        .map(Some)
        .ok_or_else(unreadable)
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
                Some("Previous goal paused · Usage may have reset · Session settings pending")
            }
            Err(CodexError::Driver(DriverError::Refused(refusal)))
                if refusal.code == RefusalCode::SessionPermissionLevelNotOffered =>
            {
                Some("Previous goal paused · Usage may have reset · Permission level unavailable")
            }
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    Ok((
        ThreadGoalSetParams {
            thread_id: thread_id.to_owned(),
            origin: ThreadGoalMutationOrigin::User,
            objective: Some(goal.objective.as_str().to_owned()),
            status: if pause_reason.is_some() {
                ThreadGoalStatus::Paused
            } else {
                goal.status
            },
            token_budget: GoalBudget::Restore(goal.token_budget),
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

#[cfg(test)]
mod tests;
