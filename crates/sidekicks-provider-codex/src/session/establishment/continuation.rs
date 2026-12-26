//! A lead run whose turn the end of its Codex service cut, continued at the next start. On the
//! daemon's own service Codex gives a client no continue, so the daemon ends the cut turns in the
//! log and starts one turn with Codex's own continuation words, which the run holds as its next
//! turn, as Codex's own recovery does for itself; the run then answers still running. On a service
//! the daemon only joined, Codex continued the cut turn itself before the daemon came back and
//! sends it no start of that turn, so the daemon ends the cut turns in the log and holds the turn
//! the resume's page shows continuing them as the run's next, marked to pause at its next step
//! end where the lead was pausing, or ended as the pause's turn where it is already over. A lead
//! held on the person is not continued at the start, nor a pausing lead on its own service.
//! A joined service's continuation of a lead held on the person is marked held, so its end is
//! written as the daemon's and the lead keeps waiting for the person's answer.
//!
//! Once the person answered, the lead's continue carries the answers: a turn the daemon starts
//! for the lead holds them after Codex's continuation words, and a continuation Codex still runs
//! for it is held and the answers steered into it under this attempt's own client
//! id, a turn holding them started instead where that continuation ended first. The person's
//! restart of a session whose conversation resumes in place carries them the same way.

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::events::TurnEndCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::session_control::held_run_continue::{
    HeldRunContinue, compose_continuation_text,
};
use sidekicks_provider::driver::session_control::{
    ContinueReceipt, DriverResumeResult, LiveRunResume, ProviderTurnAnswer, ResumedRunAnswer,
};
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::run::posture::RunDelivery;
use sidekicks_provider::run::turn_end::TurnOutcome;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::CodexSessionEstablishment;
use super::answer_steer::{CodexAnswerSteer, CodexAnswerTarget};
use super::resumed_thread::CodexResumedThread;
use crate::app_server_protocol::{TURN_START_METHOD, TurnItemsView};
use crate::run::routes::{CodexRunBinding, CodexRunRoutes};
use crate::run::start::record::{
    CodexAcceptedRunTurn, CodexTurnAuthority, CodexTurnRequest, CodexTurnStartOutcome,
    apply_run_turn_acceptance, check_turn_authority, compose_run_turn, route_accepted_turn,
};
use crate::service::registry::CodexServiceRegistry;
use crate::session::calls::CodexSessionCallDependencies;
use crate::session::errors::CodexError;
use crate::session::history::{CodexListedTurn, read_codex_resumed_newest_turn};
use crate::session::inbound::CodexSessionInbound;
use crate::session::lifecycle_call::CodexLifecycleCall;
use crate::session::owed_turn_ends::{is_codex_turn_in_progress, read_codex_listed_turn};
use crate::session::state::{CodexSessionRecord, CodexTurnMessage};
use crate::thread::view::CodexThreadStatus;
use crate::transport::connection::{CODEX_REQUEST_TIMEOUT, CodexAppServerConnection};
use crate::turn_evidence::CodexTurnStatus;

pub(crate) mod receipt;

/// Codex's own words for the turn that continues work its server's restart interrupted.
pub(crate) const CODEX_CONTINUATION_TEXT: &str = "The server restarted and \
     interrupted the previous turn. Continue the unfinished work from \
     the saved conversation. Check the current state before repeating actions that may already \
     have completed.";

/// Codex's own classification of the caller that starts a turn recovering from its restart.
const DAEMON_RECOVERY_TURN_TRIGGER: &str = "daemon_recovery";

/// The person's answers a restart carries to the session's held lead: its continue, the session's
/// live runs it reads, and the lead's agent, whose deliveries a turn carrying them goes to.
pub(crate) struct CodexHeldLeadContinue {
    /// The queue's proposed binding for this hand, even on a reused process.
    pub(crate) hand: RuntimeBindingId,
    /// The continue the queue composed.
    pub(crate) held_run_continue: HeldRunContinue,
    /// The session's live runs, the lead among them.
    pub(crate) live_runs: Vec<LiveRunResume>,
    /// The lead's agent.
    pub(crate) agent_id: AgentId,
    /// The conversation and payer this restart was asked to recover.
    pub(crate) thread: String,
    /// Original payer, before waiting for the service.
    pub(crate) account: ProviderAccountId,
    /// A restart abandoned by its caller cannot supply a later request.
    pub(crate) cancel: CancellationToken,
}

// A continuation turn to start: the first turn of the chain it continues, as Codex names it, and
// its words.
struct ContinuationTurn {
    root_turn_id: Option<String>,
    words: String,
    answer: Option<Arc<CodexAnswerTarget>>,
}

/// The turns of a lead run the service's end cut, and the first turn of the newest one's chain.
pub(super) struct CutTurns {
    // The number of each open turn Codex knows by id, oldest first.
    turn_numbers: Vec<SafeInt<1>>,
    // The newest cut turn's root as Codex lists it; `None` where it is not listed or names none.
    root_turn_id: Option<String>,
}

/// An adopted turn is observable. Only a new turn started with the answers
/// or the exact steer echo confirms that the provider received them.
#[derive(Default)]
pub(super) struct Continuations {
    /// Outcomes for runs continued by Codex or by the driver.
    pub(super) runs: Vec<ResumedRunAnswer>,
    carried: Option<ContinueReceipt>,
    hand: Option<RuntimeBindingId>,
    cancel: Option<CancellationToken>,
}

impl Continuations {
    fn started(&mut self, run_id: RunId, start: Result<(), CodexError>, with_answers: bool) {
        let turn = match start {
            Ok(()) => {
                if with_answers {
                    self.carried = Some(ContinueReceipt::Delivered(run_id));
                }
                ProviderTurnAnswer::StillRunning
            }
            Err(CodexError::Unanswered { .. }) if with_answers => {
                self.carried = Some(ContinueReceipt::Unconfirmed(run_id));
                ProviderTurnAnswer::Waiting
            }
            Err(error) => {
                tracing::warn!(
                    %run_id,
                    error = &error as &(dyn Error + 'static),
                    "codex could not start a continuation"
                );
                ProviderTurnAnswer::Gone
            }
        };
        self.runs.push(ResumedRunAnswer { run_id, turn });
    }
}

impl CodexSessionEstablishment {
    /// Continues each lead run of `live_runs` whose turns the end of its service cut, on the
    /// conversation `record` holds on `connection` as the resume read it, `resumed`, its
    /// deliveries on `binding`. On the daemon's own service, with the conversation idle, its cut
    /// turns are ended in the log as the daemon's restart interrupted them, and one turn started
    /// with Codex's own continuation words is held as the run's next turn: the run answers
    /// `StillRunning`, or `Gone` where Codex refused the turn; the lead `held_run_continue` names
    /// has the person's answers after the words. On a service the daemon only joined, the turn
    /// Codex continued it in is adopted instead, as `adopt_continued_turns` says. A run whose cut
    /// turn's end could not be written is not taken, and answers as Codex's listing has it.
    pub(super) async fn continue_cut_runs(
        &self,
        record: &mut CodexSessionRecord,
        connection: &CodexAppServerConnection,
        live_runs: &[LiveRunResume],
        resumed: &CodexResumedThread,
        binding: &CodexRunBinding,
        held_run_continue: Option<&HeldRunContinue>,
    ) -> Continuations {
        record.inbound.answer_echo.listen(
            record.session_id,
            self.dependencies.continue_given_back.port(),
        );
        let mut continued = Continuations::default();
        if !record.service.kind().is_daemons_own() {
            continued.runs = self
                .adopt_continued_turns(record, live_runs, resumed, binding)
                .await;
            return continued;
        }
        // A thread not idle would fold the turn into the one it runs.
        if resumed.status != Some(CodexThreadStatus::Idle) || record.needs_hook_fork {
            return continued;
        }
        let listed_turns = &resumed.listed_turns;
        for run in live_runs {
            let Some(cut) = find_cut_turns(run, live_runs, listed_turns) else {
                continue;
            };
            if !self.end_cut_turns(record, run, &cut.turn_numbers).await {
                continue;
            }
            let held = held_run_continue.filter(|held| held.lead_run_id == run.run_id);
            let continuation = ContinuationTurn {
                root_turn_id: cut.root_turn_id,
                words: compose_continuation_words(held),
                answer: if let Some(held) = held {
                    let Some(target) = CodexAnswerTarget::capture(
                        record,
                        connection,
                        binding.clone(),
                        binding.binding_id.clone(),
                        receipt::new_turn_key(&binding.binding_id),
                        None,
                        held.dispatch.clone(),
                    ) else {
                        continue;
                    };
                    Some(target)
                } else {
                    None
                },
            };
            let turn = self
                .start_continuation(record, connection, run, continuation, listed_turns, binding)
                .await;
            continued.started(run.run_id, turn, held.is_some());
        }
        continued
    }

    /// Carries the person's answers `held_run_continue` holds to its lead where `continued`, the
    /// runs the cut turns' continue took, holds no turn carrying them yet. A lead with a
    /// continuation Codex still runs has it marked held, so its end leaves the lead live, and
    /// answers the steer owed it; a lead with no turn Codex runs, on an idle conversation, has
    /// its cut turns ended and a turn started with Codex's continuation words and the answers,
    /// added to `continued`. A lead the daemon's own service's continue already took, or one
    /// whose cut turns' end could not be written, is left as it stands.
    #[expect(
        clippy::too_many_arguments,
        reason = "the resume's record, connection, runs, status, turns, binding and continues"
    )]
    pub(super) async fn continue_held_lead(
        &self,
        record: &mut CodexSessionRecord,
        connection: &CodexAppServerConnection,
        live_runs: &[LiveRunResume],
        status: Option<CodexThreadStatus>,
        listed_turns: &[CodexListedTurn],
        binding: &CodexRunBinding,
        held_run_continue: Option<&HeldRunContinue>,
        continued: &mut Continuations,
    ) -> Option<CodexAnswerSteer> {
        // An active turn can still be using the previous hook address. Leave its answers
        // with the caller until the checked fork, without steering that turn.
        if record.needs_hook_fork {
            return None;
        }
        let held = held_run_continue?;
        let run = live_runs
            .iter()
            .find(|run| run.run_id == held.lead_run_id)?;
        let existing = continued
            .runs
            .iter()
            .find(|taken| taken.run_id == run.run_id);
        let running_turn_id = match existing {
            Some(_) if record.service.kind().is_daemons_own() => return None,
            Some(taken) if matches!(taken.turn, ProviderTurnAnswer::StillRunning) => {
                Some(record.newest_active_turn_for_run(run.run_id)?.to_owned())
            }
            Some(_) => return None,
            None => run
                .open_turns
                .iter()
                .filter_map(|turn| turn.provider_turn_id.as_ref().map(ProviderTurnId::as_str))
                .find(|turn_id| {
                    listed_turns.iter().any(|listed| {
                        listed.id == *turn_id && is_codex_turn_in_progress(&listed.turn)
                    })
                })
                .map(str::to_owned),
        };
        let message_id =
            receipt::new_turn_key(continued.hand.as_ref().unwrap_or(&binding.binding_id));
        let target = CodexAnswerTarget::capture(
            record,
            connection,
            binding.clone(),
            continued
                .hand
                .as_ref()
                .unwrap_or(&binding.binding_id)
                .clone(),
            message_id,
            continued.cancel.clone(),
            held.dispatch.clone(),
        )?;
        if let Some(turn_id) = running_turn_id {
            record.held_continuation_turn_ids.insert(turn_id.clone());
            record
                .answer_steer_by_turn_id
                .insert(turn_id.clone(), target.answer.clone());
            return Some(CodexAnswerSteer {
                run_id: run.run_id,
                turn_id,
                answer_text: compose_answer_text(held),
                target,
            });
        }
        let cut = read_cut_turns(run, listed_turns);
        if status != Some(CodexThreadStatus::Idle) || (cut.is_none() && !run.open_turns.is_empty())
        {
            return None;
        }
        let root_turn_id = match cut {
            Some(cut) => {
                if !self.end_cut_turns(record, run, &cut.turn_numbers).await {
                    return None;
                }
                cut.root_turn_id
            }
            None => None,
        };
        let continuation = ContinuationTurn {
            root_turn_id,
            words: compose_continuation_words(Some(held)),
            answer: Some(target),
        };
        let turn = self
            .start_continuation(record, connection, run, continuation, listed_turns, binding)
            .await;
        continued.started(run.run_id, turn, true);
        None
    }

    /// Carries `held`'s answers to its lead once the conversation `record` holds resumed in place,
    /// Codex reading it `status` with the turns `listed_turns`, as an adoption carries them: a
    /// continuation Codex still runs is held and answers the steer owed it, and a lead with no
    /// turn on an idle conversation gets one holding Codex's continuation words and the answers,
    /// its answer in `result` set still running. A lead whose step bound or connection could not
    /// be read gets nothing, so `result` gives its answers back; that is logged.
    pub(crate) async fn continue_held_lead_in_place(
        &self,
        record: &mut CodexSessionRecord,
        connection: &CodexAppServerConnection,
        status: Option<CodexThreadStatus>,
        listed_turns: &[CodexListedTurn],
        held: &CodexHeldLeadContinue,
        result: &mut DriverResumeResult,
    ) -> Option<CodexAnswerSteer> {
        if held.cancel.is_cancelled()
            || held.thread != record.thread_id
            || held.agent_id != record.lead_agent_id
            || held.account != record.provider_account_id
        {
            return None;
        }
        record.inbound.answer_echo.listen(
            record.session_id,
            self.dependencies.continue_given_back.port(),
        );
        let binding_id = record.binding_id.clone()?;
        let read = async {
            let context = self
                .resolve_spawn_context(record.session_id, &record.provider_account_id)
                .await?;
            super::mcp_read::CodexCall::new(
                &record.service,
                &record.provider_account_id,
                connection,
            )?;
            Ok::<_, CodexError>(context.step_bound)
        };
        let step_bound = match read.await {
            Ok(read) => read,
            Err(error) => {
                tracing::warn!(
                    session_id = %record.session_id,
                    run_id = %held.held_run_continue.lead_run_id,
                    error = &error as &(dyn Error + 'static),
                    "the person's answers could not be carried to the codex lead the restart \
                     resumed"
                );
                return None;
            }
        };
        if held.cancel.is_cancelled() {
            return None;
        }
        let binding = CodexRunBinding {
            session_id: record.session_id,
            binding_id,
            agent_id: record.lead_agent_id,
            step_bound,
        };
        let mut continued = Continuations {
            hand: Some(held.hand.clone()),
            cancel: Some(held.cancel.clone()),
            ..Continuations::default()
        };
        let answer_steer = self
            .continue_held_lead(
                record,
                connection,
                &held.live_runs,
                status,
                listed_turns,
                &binding,
                Some(&held.held_run_continue),
                &mut continued,
            )
            .await;
        answer_continued_runs(result, &continued);
        answer_steer
    }

    // Adopts, on a service the daemon only joined, the turn Codex continued each lead's cut turns
    // in before the daemon came back, since Codex sends a client that joins later no start of
    // it: a lead with no parent, running, pausing or waiting on the person, whose continuation the
    // resume's page shows. A continuation still running ends the cut turns in the log, is held as
    // the run's turn on `binding` and opened after their end, and answers `StillRunning`; a
    // pausing lead's is marked to pause at its next step end, as the pause asked of it would. One
    // already over, on a running or waiting lead with no stop pending, is held unopened, so its
    // listed end, routed as the session opens, opens it and ends the run, and answers
    // `EndedByProvider`; on a pausing lead it is opened as the pause's turn, so its listed end
    // pauses the run. A lead held on the person, its own ask or a helper's beneath it, has its
    // continuation marked held, so either end of it, live or listed, is written as the daemon's
    // and leaves the run waiting for the answer: one already over answers `Waiting`. A stopping
    // lead's ended continuation, a run whose cut turn's end could not be written, and a lead with
    // no continuation are not taken.
    async fn adopt_continued_turns(
        &self,
        record: &mut CodexSessionRecord,
        live_runs: &[LiveRunResume],
        resumed: &CodexResumedThread,
        binding: &CodexRunBinding,
    ) -> Vec<ResumedRunAnswer> {
        if !matches!(
            resumed.status,
            Some(CodexThreadStatus::Active | CodexThreadStatus::Idle)
        ) {
            return Vec::new();
        }
        let run_routes = &self.dependencies.run_routes;
        let mut continued = Vec::new();
        for run in live_runs {
            let is_lead = run.is_lead();
            let is_live = matches!(
                run.run_state,
                RunState::Running
                    | RunState::Pausing
                    | RunState::WaitingForApproval
                    | RunState::WaitingForInput
            );
            if !is_lead || !is_live {
                continue;
            }
            let Some(cut) = read_cut_turns(run, &resumed.listed_turns) else {
                continue;
            };
            let Some(continuation) = find_continuation_turn(run, &cut, resumed) else {
                continue;
            };
            let is_running = is_codex_turn_in_progress(&continuation.turn);
            let is_held = run.is_held(live_runs);
            // A stop pending on the lead settles it once its continuation is over.
            if (!is_running && run.is_stopping)
                || !self.end_cut_turns(record, run, &cut.turn_numbers).await
            {
                continue;
            }
            run_routes.add_active_turn(record, continuation.id.clone(), run.run_id);
            run_routes.bind_run(run.run_id, record.session_id);
            run_routes.bind_run_delivery(run.run_id, binding.clone());
            if is_held {
                record
                    .held_continuation_turn_ids
                    .insert(continuation.id.clone());
            }
            let turn = if is_running {
                if run.run_state == RunState::Pausing {
                    record
                        .pause_run_id_by_turn_id
                        .insert(continuation.id.clone(), run.run_id);
                }
                self.dependencies
                    .delivery
                    .open_started_turn(record, &continuation.id)
                    .await;
                ProviderTurnAnswer::StillRunning
            } else if is_held {
                ProviderTurnAnswer::Waiting
            } else {
                // A pausing lead's continuation is the pause's turn, so its listed end pauses it.
                if run.run_state == RunState::Pausing {
                    record
                        .paused_run_id_by_interrupted_turn_id
                        .insert(continuation.id.clone(), run.run_id);
                    self.dependencies
                        .delivery
                        .open_started_turn(record, &continuation.id)
                        .await;
                }
                ProviderTurnAnswer::EndedByProvider
            };
            continued.push(ResumedRunAnswer {
                run_id: run.run_id,
                turn,
            });
        }
        continued
    }

    // Ends `run`'s cut `turn_numbers` in the log as the daemon's restart interrupted them, never
    // as Codex's end, which would end the run. Answers whether every end holds; a failed write is
    // logged, and the run is left to the restart's settle.
    async fn end_cut_turns(
        &self,
        record: &CodexSessionRecord,
        run: &LiveRunResume,
        turn_numbers: &[SafeInt<1>],
    ) -> bool {
        let engine = self.dependencies.delivery.engine();
        for &turn_number in turn_numbers {
            let ended = engine
                .record_daemon_turn_end(
                    run.run_id,
                    turn_number,
                    TurnOutcome::Interrupted(Some(TurnEndCause::DaemonRestart)),
                )
                .await;
            if let Err(error) = ended {
                tracing::warn!(
                    session_id = %record.session_id,
                    run_id = %run.run_id,
                    turn_number = turn_number.get(),
                    error = &*error as &(dyn Error + 'static),
                    "a cut codex turn's end could not be written, so its run is not continued"
                );
                return false;
            }
        }
        true
    }

    // Continue on this conversation only. A held answer needs its exact echo.
    // Other continuations can be found in the turn listing or owed for one
    // request window. Never resend or wait on this actor's own fork.
    async fn start_continuation(
        &self,
        record: &mut CodexSessionRecord,
        connection: &CodexAppServerConnection,
        run: &LiveRunResume,
        continuation: ContinuationTurn,
        listed_turns: &[CodexListedTurn],
        binding: &CodexRunBinding,
    ) -> Result<(), CodexError> {
        let _payer = record
            .service
            .hold_payer(&record.provider_account_id, connection)?;
        let delivery = RunDelivery::for_existing(&self.dependencies.execution_postures, run.run_id);
        let authority = check_turn_authority(
            record,
            &self.dependencies.config_forks,
            connection,
            None,
            delivery.as_ref().map(|gate| (run.run_id, gate)),
        )
        .await?;
        if let CodexTurnAuthority::ForkOwed = authority {
            return Err(CodexError::TurnWithdrawn { run_id: run.run_id });
        }
        let request = CodexTurnRequest {
            held_target: None,
            messages: vec![CodexTurnMessage {
                text: continuation.words,
                skills: Vec::new(),
                attachments: Vec::new(),
            }],
            client_message_ids: Vec::new(),
            model: None,
            larger_window: None,
            effort: None,
            output_speed: None,
            output_speed_for_turn: None,
            output_schema: None,
        };
        let (mut params, run_turn) = compose_run_turn(record, connection, request).await?;
        params.turn_trigger = Some(DAEMON_RECOVERY_TURN_TRIGGER.to_owned());
        params.root_turn_id = continuation.root_turn_id;
        if delivery.is_some_and(|gate| !gate.confirm(run.run_id, &record.running_posture())) {
            return Err(CodexError::TurnWithdrawn { run_id: run.run_id });
        }
        let (outcome, confirmed) = receipt::start(
            record,
            connection,
            run.run_id,
            continuation.answer.as_deref(),
            listed_turns,
            &mut params,
        )
        .await?;
        let turn_id = match outcome {
            CodexTurnStartOutcome::Started { turn_id } => {
                if continuation.answer.is_some()
                    && (listed_turns.iter().any(|listed| listed.id == turn_id)
                        || record
                            .active_turn_run(&turn_id)
                            .is_some_and(|owner| owner != run.run_id))
                {
                    return Err(receipt::unconfirmed(TURN_START_METHOD));
                }
                turn_id
            }
            CodexTurnStartOutcome::NotStarted(error) => return Err(error),
            CodexTurnStartOutcome::Unclear(_) if continuation.answer.is_some() => {
                return Err(receipt::unconfirmed(TURN_START_METHOD));
            }
            CodexTurnStartOutcome::Unclear(error) => {
                let listed_turn_ids: Vec<String> = listed_turns
                    .iter()
                    .map(|listed| listed.id.clone())
                    .collect();
                let started = find_started_continuation(
                    record,
                    &self.dependencies.services,
                    connection,
                    &listed_turn_ids,
                )
                .await?;
                let Some(started) = started else {
                    tracing::warn!(
                        session_id = %record.session_id,
                        run_id = %run.run_id,
                        error = &error as &(dyn Error + 'static),
                        "codex left a continuation's start unanswered; its run waits for the turn"
                    );
                    self.dependencies
                        .run_routes
                        .bind_run_delivery(run.run_id, binding.clone());
                    owe_codex_continuation(record, run.run_id, run_turn, listed_turn_ids);
                    return Ok(());
                };
                started.id
            }
        };
        let run_routes = &self.dependencies.run_routes;
        hold_codex_continuation_turn(run_routes, record, run.run_id, &turn_id, run_turn);
        run_routes.bind_run_delivery(run.run_id, binding.clone());
        if !confirmed {
            return Err(receipt::unconfirmed(TURN_START_METHOD));
        }
        Ok(())
    }
}

/// A run a resume answered still running whose continuation Codex may have started unseen: owed
/// the next turn Codex starts by itself until its window, one request's deadline, ends. Dropping
/// it, as a stop of the run or the session's close does, ends the window.
pub(crate) struct CodexOwedContinuation {
    /// The run.
    pub(crate) run_id: RunId,
    // What the continuation's start changes on the record once its turn is held.
    run_turn: CodexAcceptedRunTurn,
    // The turns the resume listed before the start, none of which is the continuation.
    listed_turn_ids: Vec<String>,
    // Hands the window's end to the session's task.
    _window: AbortOnDropHandle<()>,
}

/// Holds `turn_id`, a turn Codex started by itself, as the continuation `record` owes its run, if
/// it owes one, and answers whether it did; the turn's start then opens the run's next turn.
pub(crate) fn take_owed_codex_continuation(
    run_routes: &CodexRunRoutes,
    record: &mut CodexSessionRecord,
    turn_id: &str,
) -> bool {
    let Some(owed) = record.owed_continuation.take() else {
        return false;
    };
    hold_codex_continuation_turn(run_routes, record, owed.run_id, turn_id, owed.run_turn);
    true
}

/// Settles the continuation `record` owes `run_id` once its window ended, by Codex's own answer:
/// the conversation's newest turn, read once, is held as the run's where Codex lists it running
/// and none listed before names it; otherwise, the read's failure among them, the run ends as a
/// resume that found its turn gone ends it, through `engine`, and leaves its routes. A run no
/// longer owed is left as it is.
pub(crate) async fn settle_owed_codex_continuation(
    dependencies: &CodexSessionCallDependencies,
    engine: &dyn RunHost,
    record: &mut CodexSessionRecord,
    run_id: RunId,
) {
    let Some(owed) = record
        .owed_continuation
        .take_if(|owed| owed.run_id == run_id)
    else {
        return;
    };
    let run_routes = &dependencies.runs.run_routes;
    let newest = match record.service.connection() {
        Ok(connection) => {
            find_started_continuation(
                record,
                &dependencies.forks.services,
                &connection,
                &owed.listed_turn_ids,
            )
            .await
        }
        Err(error) => Err(error),
    };
    match newest {
        Ok(Some(newest)) if is_codex_turn_in_progress(&newest.turn) => {
            hold_codex_continuation_turn(run_routes, record, run_id, &newest.id, owed.run_turn);
            return;
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(
            session_id = %record.session_id,
            run_id = %run_id,
            error = &error as &(dyn Error + 'static),
            "the turn a codex run was owed could not be read; the run ends as its turn gone"
        ),
    }
    run_routes.forget_turnless_run(run_id);
    if let Err(error) = engine.end_run_on_turn_gone(run_id).await {
        tracing::warn!(
            session_id = %record.session_id,
            run_id = %run_id,
            error = &*error as &(dyn Error + 'static),
            "a codex run whose owed turn never started could not be ended"
        );
    }
}

// Owes `run_id` the continuation Codex may yet start, its window armed on the session's queue.
fn owe_codex_continuation(
    record: &mut CodexSessionRecord,
    run_id: RunId,
    run_turn: CodexAcceptedRunTurn,
    listed_turn_ids: Vec<String>,
) {
    let inbound = record.inbound.clone();
    let window = AbortOnDropHandle::new(tokio::spawn(async move {
        tokio::time::sleep(CODEX_REQUEST_TIMEOUT).await;
        let (reply, _unheard) = oneshot::channel();
        // A task that ended let its record go, and the owed continuation with it.
        let _gone = inbound.push(CodexSessionInbound::Lifecycle(
            CodexLifecycleCall::SettleOwedContinuation { run_id, reply },
        ));
    }));
    record.owed_continuation = Some(Box::new(CodexOwedContinuation {
        run_id,
        run_turn,
        listed_turn_ids,
        _window: window,
    }));
}

// Holds `turn_id` as `run_id`'s continuation, which carries the daemon's words, not a queued
// message, so nothing opened it. Its frames wait unread in the session's queue, so it has settled
// no speed yet: the acceptance answers a speed only for a turn already over.
fn hold_codex_continuation_turn(
    run_routes: &CodexRunRoutes,
    record: &mut CodexSessionRecord,
    run_id: RunId,
    turn_id: &str,
    run_turn: CodexAcceptedRunTurn,
) {
    let (_, input) = apply_run_turn_acceptance(record, run_id, turn_id, run_turn);
    if route_accepted_turn(run_routes, record, run_id, turn_id, None) {
        record
            .turn_input_by_turn_id
            .insert(turn_id.to_owned(), input);
    }
}

/// Puts each answer of `continued` in place of its run's in `result`, adding one `result` does
/// not name.
pub(super) fn answer_continued_runs(result: &mut DriverResumeResult, continued: &Continuations) {
    let DriverResumeResult::Resumed {
        runs,
        carried_continue,
        ..
    } = result
    else {
        return;
    };
    *carried_continue = continued.carried;
    for taken in &continued.runs {
        match runs.iter_mut().find(|answer| answer.run_id == taken.run_id) {
            Some(answer) => answer.turn = taken.turn,
            None => runs.push(taken.clone()),
        }
    }
}

/// `run`'s cut turns: each of its open turns Codex knows by id the service's end cut, listed
/// interrupted with no end time, which a cold load gives a turn that was running, or not listed.
/// A turn listed running, finished, failed, or stopped with its end time answers none.
pub(super) fn read_cut_turns(
    run: &LiveRunResume,
    listed_turns: &[CodexListedTurn],
) -> Option<CutTurns> {
    let mut cut = CutTurns {
        turn_numbers: Vec::new(),
        root_turn_id: None,
    };
    for turn in &run.open_turns {
        let Some(turn_id) = turn.provider_turn_id.as_ref().map(ProviderTurnId::as_str) else {
            continue;
        };
        cut.root_turn_id = match listed_turns.iter().find(|listed| listed.id == turn_id) {
            Some(listed) => {
                let state = read_codex_listed_turn(&listed.turn);
                if state.status != Some(CodexTurnStatus::Interrupted) || state.has_completed_at {
                    return None;
                }
                state.root_turn_id
            }
            None => None,
        };
        cut.turn_numbers.push(turn.turn_number);
    }
    (!cut.turn_numbers.is_empty()).then_some(cut)
}

// Codex's continuation words, followed by the person's answers where `held_run_continue` is set.
fn compose_continuation_words(held_run_continue: Option<&HeldRunContinue>) -> String {
    held_run_continue.map_or_else(
        || CODEX_CONTINUATION_TEXT.to_owned(),
        |held| format!("{CODEX_CONTINUATION_TEXT}\n\n{}", compose_answer_text(held)),
    )
}

// The person's answers `held` carries, a helper's closed by asking the lead to continue it.
fn compose_answer_text(held: &HeldRunContinue) -> String {
    compose_continuation_text(held, |helper| ask_codex_helper_again(helper.as_str()))
}

/// Asks the lead to continue the helper at its path or by id.
pub(crate) fn ask_codex_helper_again(target: &str) -> String {
    format!(
        "Continue that helper with followup_task on {target}, so it goes on with everything it knew."
    )
}

/// Cut turns eligible for a new continuation, excluding a stopped or held lead.
pub(super) fn find_cut_turns(
    run: &LiveRunResume,
    live_runs: &[LiveRunResume],
    listed_turns: &[CodexListedTurn],
) -> Option<CutTurns> {
    if run.subagent_id.is_some() || run.is_stopping || run.run_state != RunState::Running {
        return None;
    }
    if run.is_held(live_runs) {
        return None;
    }
    read_cut_turns(run, listed_turns)
}

// The turn Codex continued `run`'s `cut` turns in: the resume's newest turn, where it is none of
// the run's open turns and leads back to the same first turn as the newest cut one. A cut turn
// whose root Codex names none of has no continuation, since any turn would then read as one.
fn find_continuation_turn<'resumed>(
    run: &LiveRunResume,
    cut: &CutTurns,
    resumed: &'resumed CodexResumedThread,
) -> Option<&'resumed CodexListedTurn> {
    let root_turn_id = cut.root_turn_id.as_deref()?;
    let newest_turn_id = resumed.newest_turn_id.as_deref()?;
    let is_open_turn = run.open_turns.iter().any(|turn| {
        turn.provider_turn_id.as_ref().map(ProviderTurnId::as_str) == Some(newest_turn_id)
    });
    if is_open_turn {
        return None;
    }
    let newest = resumed
        .listed_turns
        .iter()
        .find(|listed| listed.id == newest_turn_id)?;
    (read_codex_listed_turn(&newest.turn).root_turn_id.as_deref() == Some(root_turn_id))
        .then_some(newest)
}

// The turn an unanswered `turn/start` started on the record's conversation, as a resume's
// page shows it: its newest turn, where none of `listed_turn_ids` names it. Fails as the resume
// does.
async fn find_started_continuation(
    record: &CodexSessionRecord,
    services: &CodexServiceRegistry,
    connection: &CodexAppServerConnection,
    listed_turn_ids: &[String],
) -> Result<Option<CodexListedTurn>, CodexError> {
    let reply = record
        .reopen_thread(
            services,
            connection,
            &record.thread_id,
            TurnItemsView::NotLoaded,
            false,
        )
        .await?;
    Ok(read_codex_resumed_newest_turn(&reply)
        .filter(|newest| !listed_turn_ids.contains(&newest.id)))
}
