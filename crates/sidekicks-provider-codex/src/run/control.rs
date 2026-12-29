//! Acting on a running Codex turn: interrupting it, steering it, and pausing and continuing its
//! run. An interrupt, the person's or the daemon's, marks its turn so no later steer goes into it,
//! lets every steer sent before it reach Codex first, and once the turn's end arrived answers the
//! steers Codex dropped unechoed, which the queue gives back. A steer goes out with its files as
//! soon as it is handed over, behind the conversation's steer before it. Pauses park individual
//! pre-tool requests. Only recovery of an interrupted pause needs a fresh turn.

use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::run::failure_cause::RunFailureCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::attachments::AttachmentResolver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::delivery_dispatch::{DeliveryOrigin, dispatch_delivery};
use sidekicks_provider::driver::run_control::{
    PauseRunParams, ResumeRunOutcome, ResumeRunParams, SteerTurnEndedError, WaitingMessage,
};
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::port::run_pause::{ContinuedMessages, RunPauses};
use sidekicks_provider::run::delivery::{DeliveryBinding, InboundDelivery};
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio_util::task::TaskTracker;

use crate::DESCRIPTOR;
use crate::app_server_protocol::TURN_COMPLETED_METHOD;
use crate::attachments::resolve_codex_turn_message;
use crate::delivery::frames::CodexFrameEffects;
use crate::hooks::pause::{CodexHookPause, CodexRunPauses};
use crate::hooks::server::CodexHookEvent;
use crate::intervention::{CodexSteerAcknowledgment, CodexSteerRunRequest, CodexSteerTarget};
use crate::run::control::record::{CodexContinuePlace, CodexRunControlCall};
use crate::run::faster_model_retry::CodexFasterModelRetries;
use crate::run::routes::CodexRunRoutes;
use crate::run::start::record::CodexTurnRequest;
use crate::run::start::{CODEX_TURN_START_TIMEOUT, CodexInput, CodexRunStart};
use crate::run::steer::CodexSteerInput;
use crate::run::steer::steer_codex_run;
use crate::run::turn_end_waiters::{CodexTurnEndDeadline, CodexTurnWait};
use crate::run::turn_interrupt::interrupt_codex_turn;
use crate::session::background_terminals::end_codex_turn_commands;
use crate::session::calls::{call_codex_session, wait_for_codex_turns};
use crate::session::errors::{CodexError, read_codex_failure_words};
use crate::session::establishment::continuation::CODEX_CONTINUATION_TEXT;
use crate::session::fork::config_change::CodexConfigForks;
use crate::session::inbound::{CodexSessionCall, CodexSessionInbound, CodexSessionInboundSender};
use crate::session::slots::CodexSessionSlots;
use crate::session::state::{CodexSessionRecord, CodexSteerContent, CodexTurnMessage};

pub(crate) mod record;

/// What run control acts through.
pub(crate) struct CodexRunControlDependencies {
    /// The sessions' slots, through which run control reaches a session's queue.
    pub(crate) slots: Arc<CodexSessionSlots>,
    /// The config forks a continue waits for.
    pub(crate) config_forks: Arc<CodexConfigForks>,
    /// The driver's run routes.
    pub(crate) run_routes: Arc<CodexRunRoutes>,
    /// Each lead and helper holds its own pre-tool callbacks.
    pub(crate) helper_pauses: Arc<CodexRunPauses>,
    /// The run start, which a continue starts its turn through and an interrupt withdraws a
    /// start in flight from.
    pub(crate) run_start: Arc<CodexRunStart>,
    /// The faster-model retries, which an interrupt stops.
    pub(crate) retries: Arc<CodexFasterModelRetries>,
    /// Binds a message's staged files.
    pub(crate) attachments: Arc<dyn AttachmentResolver>,
    /// The run engine's dispatch, which takes a run's `paused` and a lost continue's end.
    pub(crate) dispatch: Arc<dyn InboundDispatch>,
    /// The pause and continue of runs, which settles the messages a continue's start took.
    pub(crate) run_pauses: Arc<PortRegistration<Arc<dyn RunPauses>>>,
    /// The messages waiting for paused runs, as the queue holds them.
    pub(crate) continued_messages: Arc<PortRegistration<Arc<dyn ContinuedMessages>>>,
    /// Pause reporting and continuation starts run off the session's task.
    pub(crate) tasks: TaskTracker,
}

/// Interrupts, steers, pauses and continues runs on their live turns.
pub(crate) struct CodexRunControl {
    /// The session routes and daemon ports used to deliver a control.
    pub(crate) dependencies: CodexRunControlDependencies,
}

impl CodexRunControl {
    /// Run control acting through `dependencies`.
    pub(crate) fn new(dependencies: CodexRunControlDependencies) -> Self {
        Self { dependencies }
    }

    /// Interrupts the run's live turn and answers the steers Codex dropped. A retry in flight is
    /// stopped instead, the commands its held turn left running ended, and answers no steers,
    /// since that turn's end gave its dropped steers back to the queue; a retry whose new turn
    /// already runs is interrupted as that live turn. A turn start in flight is withdrawn, its
    /// turn interrupted once Codex names it. A helper's run has its own conversation's running
    /// turn interrupted and its commands ended, its lead going on, and answers no steers. A run
    /// with no turn in flight answers at once with nothing sent. Fails as
    /// [`interrupt_codex_run`] does, and as a helper's interrupt request fails.
    pub(crate) async fn interrupt_run(
        &self,
        run_id: RunId,
    ) -> Result<Vec<QueueItemId>, CodexError> {
        if let Some(stopped) = self.dependencies.retries.cancel(run_id).await? {
            end_codex_turn_commands(
                &stopped.connection,
                &stopped.held_thread_id,
                &stopped.held_turn_id,
            )
            .await;
            return Ok(Vec::new());
        }
        if self.dependencies.run_start.withdraw_turn_start(run_id) {
            return Ok(Vec::new());
        }
        let Some(session_id) = self.dependencies.run_routes.session_id_for(run_id) else {
            return self.interrupt_helper_run(run_id).await;
        };
        let inbound = self.dependencies.slots.require_live(session_id)?;
        interrupt_codex_run(&inbound, run_id).await
    }

    /// Steers one message and its files into the run's live turn as soon as it is handed over,
    /// once Codex answered the conversation's steer before it. Fails with `SteerTurnEnded` when
    /// the run's turn has ended or an interrupt is stopping it, before or while the steer waited,
    /// and as the files and the send fail.
    pub(crate) async fn steer_run(
        &self,
        request: CodexSteerRunRequest,
    ) -> Result<CodexSteerAcknowledgment, DriverError> {
        let run_id = request.run_id;
        let session_id = match &request.target {
            Some(CodexSteerTarget::Helper { route, .. }) => route.session_id,
            Some(CodexSteerTarget::Turn(_) | CodexSteerTarget::Caller(_)) | None => self
                .dependencies
                .run_routes
                .session_id_for(run_id)
                .ok_or(SteerTurnEndedError { run_id })?,
        };
        let inbound = self.dependencies.slots.require_live(session_id)?;
        let input = self.compose_steer_input(
            session_id,
            WaitingMessage {
                origin: request.origin,
                id: request.client_idempotency_key,
                content: request.content,
                attachments: request.attachments,
                skills: request.skills,
            },
        );
        steer_codex_run(
            &inbound,
            run_id,
            request.target,
            request.client_idempotency_key,
            if request.requires_build {
                CodexSteerContent::Build
            } else {
                CodexSteerContent::Message
            },
            input,
        )
        .await
    }

    /// Hold the selected run's next callback. Refuse when its route or hooks are unavailable.
    pub(crate) async fn pause_run(&self, params: PauseRunParams) -> Result<(), DriverError> {
        let inbound = self.dependencies.slots.require_live(params.session_id)?;
        if let Some(route) = self.dependencies.run_routes.helper_route(params.run_id) {
            let _control = self.dependencies.run_routes.control_helper(params.run_id)?;
            if route.session_id != params.session_id
                || !self
                    .dependencies
                    .run_routes
                    .controls_helper(params.run_id, &route)
            {
                return Err(SteerTurnEndedError {
                    run_id: params.run_id,
                }
                .into());
            }
            if !route.has_hooks {
                return Err(DomainError::new(
                    "This helper cannot pause without a tool hook",
                    RefusalCode::ProviderCapabilityUnsupported,
                )
                .into());
            }
            self.dependencies.helper_pauses.pause(
                &route.thread_id,
                sidekicks_provider::driver::hook_pauses::PausedRole::Helper,
                CodexHookPause::helper(params.session_id, params.run_id),
                false,
            )?;
            return Ok(());
        }
        call_codex_session(&inbound, |reply| {
            CodexSessionCall::RunControl(CodexRunControlCall::MarkPause {
                run_id: params.run_id,
                reply,
            })
        })
        .await??;
        Ok(())
    }

    /// Release live calls once or continue an interrupted pause. A failed steer leaves
    /// the hold in place. Report lost callbacks without repeating the original operation.
    pub(crate) async fn resume_run(
        &self,
        params: ResumeRunParams,
    ) -> Result<ResumeRunOutcome, DriverError> {
        let session_id = params.session_id;
        if let Some(route) = self.dependencies.run_routes.helper_route(params.run_id) {
            if route.session_id != session_id {
                return Err(SteerTurnEndedError {
                    run_id: params.run_id,
                }
                .into());
            }
            return self
                .send_helper_messages(
                    params.run_id,
                    route,
                    params.messages,
                    sidekicks_provider::driver::run_control::SteerRank::NextStep,
                )
                .await;
        }
        self.dependencies.config_forks.join(session_id).await;
        let inbound = self.dependencies.slots.require_live(session_id)?;
        let place = call_codex_session(&inbound, |reply| {
            CodexSessionCall::RunControl(CodexRunControlCall::PlaceContinue { params, reply })
        })
        .await?;
        let continued = match place {
            CodexContinuePlace::SteerInto { turn_id, params } => {
                let run_id = params.run_id;
                let steered = !params.messages.is_empty();
                self.steer_waiting(
                    &inbound,
                    CodexSteerTarget::Turn(turn_id.clone()),
                    session_id,
                    run_id,
                    params.messages,
                )
                .await?;
                return call_codex_session(&inbound, |reply| {
                    CodexSessionCall::RunControl(CodexRunControlCall::ReleasePause {
                        run_id,
                        turn_id,
                        steered,
                        reply,
                    })
                })
                .await?;
            }
            CodexContinuePlace::AwaitsPause { resolved } => {
                resolved.await.unwrap_or_else(|_let_go| {
                    Err(CodexError::Transport {
                        detail:
                            "The session's conversation was let go before the continue could start."
                                .to_owned(),
                        cause: None,
                    }
                    .into())
                })
            }
            CodexContinuePlace::StartTurn(params) => {
                Ok(self.continue_run(&inbound, params).await?)
            }
        };
        continued.map(|()| ResumeRunOutcome::default())
    }

    /// Confirm an actual held request after any overlapping calls settle. Neither
    /// a completion on its own nor a yield from a code cell can pause a run.
    pub(crate) fn confirm_pause(
        self: &Arc<Self>,
        record: &CodexSessionRecord,
        thread: &str,
        turn: &str,
        effects: &dyn CodexFrameEffects,
    ) {
        let routes = &self.dependencies.run_routes;
        let Some(hook) = routes.hook_run(record.session_id, thread, Some(turn)) else {
            return;
        };
        let run_id = hook.run_id;
        let (binding, account) = if let Some(helper) = routes.helper_route(run_id) {
            (helper.binding_id, helper.provider_account_id)
        } else if let Some(binding) = routes.binding_for(run_id) {
            (binding.binding_id, record.provider_account_id.clone())
        } else {
            return;
        };
        if !lock(&routes.helper_holds).confirm(record, thread, turn, run_id) {
            return;
        }
        if thread == record.thread_id {
            effects.on_turn_paused(record.session_id);
        }
        let control = Arc::clone(self);
        self.dependencies.tasks.spawn(async move {
            control
                .report_pause(
                    run_id,
                    binding,
                    account,
                    CodexHookEvent::PreToolUse.config_name(),
                )
                .await;
        });
    }

    /// Acts on the end of the turn `turn_id`, on the session's task: a pause waiting for a step
    /// that never came is dropped, and a pause's interrupted turn reports its run paused, or
    /// starts the continue asked for meanwhile off the task and answers its resume. A continue
    /// that cannot start is answered its failure, so its resume leaves the messages waiting, and
    /// the run reads paused.
    pub(crate) async fn observe_turn_ended(
        self: &Arc<Self>,
        record: &mut CodexSessionRecord,
        turn_id: &str,
    ) {
        record.pause_run_id_by_turn_id.remove(turn_id);
        let Some(run_id) = record.paused_run_id_by_interrupted_turn_id.remove(turn_id) else {
            return;
        };
        let provider_account_id = record.provider_account_id.clone();
        if let Some(waiting) = record.continues_awaiting_pause.remove(&run_id) {
            let control = Arc::clone(self);
            let inbound = record.inbound.clone();
            self.dependencies.tasks.spawn(async move {
                let started = control.continue_run(&inbound, waiting.params).await;
                let is_started = started.is_ok();
                let _unheard = waiting.started.send(started.map_err(DriverError::from));
                if !is_started {
                    control.report_run_paused(run_id, provider_account_id).await;
                }
            });
            return;
        }
        self.report_run_paused(run_id, provider_account_id).await;
    }

    // Reports the run `run_id` paused, its pause's interrupted turn ended; a run with no binding
    // left is already ended.
    async fn report_run_paused(&self, run_id: RunId, provider_account_id: ProviderAccountId) {
        let Some(binding) = self.dependencies.run_routes.binding_for(run_id) else {
            return;
        };
        self.report_pause(
            run_id,
            binding.binding_id,
            provider_account_id,
            TURN_COMPLETED_METHOD,
        )
        .await;
    }

    async fn report_pause(
        &self,
        run_id: RunId,
        binding_id: RuntimeBindingId,
        provider_account_id: ProviderAccountId,
        method: &'static str,
    ) {
        let change = RunStateReport {
            expected_state: Some(RunState::Pausing),
            ..RunStateReport::new(run_id, RunStateEntry::Paused)
        };
        Box::pin(dispatch_delivery(
            &*self.dependencies.dispatch,
            DeliveryOrigin {
                provider: DESCRIPTOR.provider_id(),
                provider_account_id: Some(provider_account_id),
                raw_wire_type: Some(method),
            },
            InboundDelivery::RunLifecycle {
                binding: DeliveryBinding {
                    binding_id,
                    operation: None,
                },
                change,
                turn_end: None,
                is_daemon_interrupt_end: false,
            },
        ))
        .await;
    }

    // Steers a run's waiting messages and their files, in send order, into its running turn.
    pub(super) async fn steer_waiting(
        &self,
        inbound: &CodexSessionInboundSender,
        target: CodexSteerTarget,
        session_id: SessionId,
        run_id: RunId,
        messages: Vec<WaitingMessage>,
    ) -> Result<(), DriverError> {
        for message in messages {
            let message_id = message.id;
            let input = self.compose_steer_input(session_id, message);
            let ack = steer_codex_run(
                inbound,
                run_id,
                Some(target.clone()),
                message_id,
                CodexSteerContent::Message,
                input,
            )
            .await?;
            self.dependencies
                .run_start
                .keep_routed_steer(session_id, message_id);
            if matches!(target, CodexSteerTarget::Helper { .. })
                && ack.acknowledged_turn_id.as_ref() != Some(&ack.targeted_turn_id)
            {
                return Err(
                    crate::session::establishment::continuation::receipt::unconfirmed(
                        crate::app_server_protocol::TURN_STEER_METHOD,
                    )
                    .into(),
                );
            }
        }
        Ok(())
    }

    // Starts a paused run's next turn with the messages that waited for it and their files, after
    // Codex's continuation words where the continue owes the cut work its continuation, then
    // checks the receipts of earlier continues that had no answer back.
    async fn continue_run(
        &self,
        inbound: &CodexSessionInboundSender,
        params: ResumeRunParams,
    ) -> Result<(), CodexError> {
        let session_id = params.session_id;
        let run_id = params.run_id;
        let Some(binding) = self.dependencies.run_routes.binding_for(run_id) else {
            return Err(CodexError::Transport {
                detail: format!("Run \"{run_id}\" has no binding to continue on."),
                cause: None,
            });
        };
        let mut messages = Vec::with_capacity(params.messages.len() + 1);
        let mut client_message_ids = Vec::with_capacity(params.messages.len());
        if params.is_continuation_owed {
            messages.push(CodexTurnMessage {
                text: CODEX_CONTINUATION_TEXT.to_owned(),
                skills: Vec::new(),
                attachments: Vec::new(),
            });
        }
        for message in &params.messages {
            messages.push(
                resolve_codex_turn_message(
                    &*self.dependencies.attachments,
                    &session_id,
                    &message.content,
                    &message.attachments,
                    &message.skills,
                )
                .await
                .map_err(|cause| CodexError::PortFailed {
                    port: "attachments",
                    cause,
                })?,
            );
            client_message_ids.push(message.id.to_string());
        }
        let grants = self
            .dependencies
            .run_start
            .reserve_input(
                session_id,
                params.messages.iter().map(|message| message.id).collect(),
            )
            .await?;
        let turn = CodexTurnRequest {
            held_target: None,
            messages,
            client_message_ids,
            model: None,
            larger_window: None,
            effort: None,
            output_speed: None,
            output_speed_for_turn: None,
            output_schema: self.dependencies.run_routes.output_schema_of(run_id),
        };
        self.dependencies
            .run_start
            .start_turn(
                inbound,
                run_id,
                binding.binding_id,
                CodexInput {
                    payload: turn,
                    grants,
                },
                None,
                &CodexTurnEndDeadline::new(CODEX_TURN_START_TIMEOUT),
            )
            .await?;
        self.confirm_kept(session_id, run_id).await;
        Ok(())
    }

    // A new turn may expose earlier receipts. Its own routing answer cannot
    // prove any of them, so leave unresolved hands for terminal settlement.
    async fn confirm_kept(&self, session_id: SessionId, run_id: RunId) {
        let settled = match (
            self.dependencies.run_pauses.require_port(),
            self.dependencies.continued_messages.require_port(),
        ) {
            (Ok(pauses), Ok(continued)) => {
                pauses
                    .confirm_kept(session_id, run_id, continued.as_ref())
                    .await
            }
            (Err(error), _) | (_, Err(error)) => Err(Box::new(error) as _),
        };
        if let Err(error) = settled {
            tracing::warn!(
                session_id = %session_id,
                run_id = %run_id,
                error = &*error as &(dyn std::error::Error + 'static),
                "the messages a continued Codex run took could not be settled"
            );
        }
    }

    // The input of one steered message: its words, picked skills and files.
    fn compose_steer_input(
        &self,
        session_id: SessionId,
        message: WaitingMessage,
    ) -> BoxFuture<'static, Result<CodexInput<CodexSteerInput>, DriverError>> {
        let attachments = Arc::clone(&self.dependencies.attachments);
        let start = Arc::clone(&self.dependencies.run_start);
        async move {
            let id = message.id;
            let message = resolve_codex_turn_message(
                &*attachments,
                &session_id,
                &message.content,
                &message.attachments,
                &message.skills,
            )
            .await
            .map_err(|cause| CodexError::PortFailed {
                port: "attachments",
                cause,
            })?;
            let grants = start.reserve_input(session_id, vec![id]).await?;
            Ok(CodexInput {
                payload: CodexSteerInput::Message(message),
                grants,
            })
        }
        .boxed()
    }
}

/// Interrupts `run_id`'s newest live turn on the session `inbound` reaches, for the person's and
/// the daemon's interrupts alike: the turn is marked first, so no later steer goes into it; the
/// steers sent before it reach Codex first; then `turn/interrupt` goes, the turn leaves its run's
/// routes and the commands it left running end. Once the turn's end arrived, or past the request
/// deadline, answers the steers it still held unechoed, which Codex's abort dropped. A run with no
/// live turn answers at once with nothing sent. Fails as the interrupt fails, the turn running on
/// as the run's.
pub(crate) async fn interrupt_codex_run(
    inbound: &CodexSessionInboundSender,
    run_id: RunId,
) -> Result<Vec<QueueItemId>, CodexError> {
    let send = call_codex_session(inbound, |reply| {
        CodexSessionCall::RunControl(CodexRunControlCall::BeginInterrupt { run_id, reply })
    })
    .await??;
    let Some(send) = send else {
        return Ok(Vec::new());
    };
    if let Some(steers_sent) = send.steers_sent {
        steers_sent.await;
    }
    let interrupted = interrupt_codex_turn(&send.connection, &send.thread_id, &send.turn_id).await;
    // A session whose task ended keeps no turn to settle.
    let _unheard = inbound
        .push(CodexSessionInbound::Call(CodexSessionCall::RunControl(
            CodexRunControlCall::SettleInterrupt {
                run_id,
                turn_id: send.turn_id.clone(),
                is_stopped: interrupted.is_ok(),
            },
        )))
        .is_ok();
    interrupted?;
    end_codex_turn_commands(&send.connection, &send.thread_id, &send.turn_id).await;
    // Codex writes every echo of the turn before its end, so what the turn still holds then is
    // what the abort dropped; past the deadline the abort, which came before the interrupt's
    // answer, already dropped it.
    let ended = wait_for_codex_turns(
        inbound,
        CodexTurnWait::End {
            turn_id: send.turn_id.clone(),
        },
        Some(&CodexTurnEndDeadline::for_request()),
    )
    .await;
    if ended.is_err() {
        // The session closed or let its record go: its close settles every message it held.
        return Ok(Vec::new());
    }
    let dropped = call_codex_session(inbound, |reply| {
        CodexSessionCall::RunControl(CodexRunControlCall::TakeDroppedSteers {
            turn_id: send.turn_id,
            reply,
        })
    })
    .await;
    Ok(dropped.unwrap_or_default())
}

/// Ends `run_id` failed on `binding_id` as a provider failure, for a run no turn of Codex's will
/// end: Codex's own words for `error` as its detail where it gave any, and `failure`, the daemon's
/// words, with the error in the service log.
pub(crate) async fn fail_codex_run(
    dispatch: &dyn InboundDispatch,
    run_id: RunId,
    binding_id: RuntimeBindingId,
    failure: &str,
    cause: Option<RunFailureCause>,
    error: &CodexError,
) {
    tracing::warn!(
        %run_id,
        error = error as &(dyn Error + 'static),
        "{failure}"
    );
    let mut change = failed_codex_run(run_id, error);
    if let RunStateEntry::Failed { failure_cause, .. } = &mut change.entry {
        *failure_cause = cause;
    }
    Box::pin(dispatch_delivery(
        dispatch,
        DeliveryOrigin {
            provider: DESCRIPTOR.provider_id(),
            provider_account_id: None,
            raw_wire_type: None,
        },
        InboundDelivery::RunLifecycle {
            binding: DeliveryBinding {
                binding_id,
                operation: None,
            },
            change,
            turn_end: None,
            is_daemon_interrupt_end: false,
        },
    ))
    .await;
}

/// A refused turn that cannot produce its own provider completion.
pub(crate) fn failed_codex_run(run_id: RunId, error: &CodexError) -> RunStateReport {
    RunStateReport {
        failure_category: Some(RunFailureCategory::ProviderFailure),
        ..RunStateReport::new(
            run_id,
            RunStateEntry::Failed {
                intended_close: None,
                failure_cause: None,
                provider_failure_detail: read_codex_failure_words(error),
                process_exit: None,
            },
        )
    }
}

#[cfg(test)]
mod tests;
