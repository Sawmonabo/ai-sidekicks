//! The person's answers carried to a held lead whose continuation Codex still runs: steered into
//! that continuation under a fresh key for this attempt once the session's task
//! runs, or, where the continuation ended before the steer was sent, put in a turn of their own
//! after Codex's continuation words. Answers that reach the lead by neither fail its run as a
//! provider failure and are given back to the queue for the next relaunch.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_provider::driver::agent_run::BindingAdmission;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::ports::ContinueGivenBackListener;
use sidekicks_provider::driver::session_control::held_run_continue::{
    ContinueAdmission, ContinueDispatch,
};
use sidekicks_provider::driver::session_control::{ContinueReceipt, DriverResumeResult};
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_std::port_registration::PortRegistration;
use tokio_util::sync::CancellationToken;

use super::CodexEstablishedSession;
use super::continuation::CODEX_CONTINUATION_TEXT;
use crate::attachments::compose_codex_message_input;
use crate::mcp::proxy::CodexProxy;
use crate::run::control::fail_codex_run;
use crate::run::routes::{CodexRunBinding, CodexRunRoutes};
use crate::run::start::record::CodexTurnRequest;
use crate::run::start::{CODEX_TURN_START_TIMEOUT, CodexRunStart};
use crate::run::steer::send_registered_codex_steer;
use crate::run::turn_end_waiters::CodexTurnEndDeadline;
use crate::service::home::CodexConversationHome;
use crate::service::hook_listing::HookAdmission;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::running_turns::CodexTurnLease;
use crate::session::calls::call_codex_session;
use crate::session::errors::CodexError;
use crate::session::inbound::{CodexSessionCall, CodexSessionInbound, CodexSessionInboundSender};
use crate::session::state::{CodexSessionRecord, CodexSteerContent, CodexTurnMessage};
use crate::thread::settings::tool_servers::ExternalServers;
use crate::transport::connection::CodexAppServerConnection;

/// The words a held lead's run is failed with when the person's answers could not reach it.
const ANSWERS_UNDELIVERED_FAILURE: &str = "The person's answers could not reach the Codex lead";

/// The steer a held lead's running continuation owes the person's answers, sent once the
/// session's task runs, and the turn that carries them where that continuation ended first.
pub(crate) struct CodexAnswerSteer {
    /// The lead.
    pub(super) run_id: RunId,
    /// The continuation Codex runs for it.
    pub(super) turn_id: String,
    /// The answers' words.
    pub(super) answer_text: String,
    /// The exact owner that accepted the held continuation.
    pub(super) target: Arc<CodexAnswerTarget>,
}

impl CodexEstablishedSession {
    /// A cold resume hands off its answer before the queue publishes the binding.
    /// Borrow that reservation for submission without extending it to a late echo.
    pub(super) fn hold_for_publication(
        &mut self,
        admission: &BindingAdmission,
        payer: CodexTurnLease,
    ) {
        if let Some(steer) = &mut self.answer_steer {
            let payer = Arc::new(payer);
            let target = Arc::get_mut(&mut steer.target)
                .expect("only the opening owns the target before steer registration");
            target.publication = Arc::downgrade(&payer);
            admission.hold(payer);
        } else {
            admission.hold(payer);
        }
    }
}

// If cancellation drops the future behind an earlier steer, retire its
// unsent registration without withdrawing a possibly queued prompt.
struct PendingSteer<'a>(Option<&'a CodexAnswerSteer>);

impl Drop for PendingSteer<'_> {
    fn drop(&mut self) {
        if let Some(steer) = self.0
            && !steer.target.answer.submitted()
        {
            let _closed = steer.target.inbound.push(CodexSessionInbound::Call(
                CodexSessionCall::WithdrawSteer {
                    turn_id: steer.turn_id.clone(),
                    message_id: steer.target.answer.message_id,
                },
            ));
        }
    }
}

/// A queued answer cannot move to another actor, thread, dial or payer.
pub(crate) struct CodexAnswerTarget {
    service: Arc<CodexService>,
    inbound: CodexSessionInboundSender,
    connection: Arc<CodexAppServerConnection>,
    registration: Option<AnswerRegistration>,
    /// Only a cold adoption can already own the login that a queued switch awaits.
    pub(crate) publication: Weak<CodexTurnLease>,
    account: ProviderAccountId,
    thread: String,
    binding: CodexRunBinding,
    hook_admission: Arc<HookAdmission>,
    cancel: Option<CancellationToken>,
    /// The original continuation admission, if the answer was queued.
    pub(crate) dispatch: Option<ContinueDispatch>,
    /// The exact attempt whose provider receipt the turn and its caller share.
    pub(crate) answer: Arc<HeldAnswer>,
}

/// A receipt remains with the turn after resume returns. This prevents a late
/// turn end from returning a hand already confirmed by provider history.
#[derive(Debug)]
pub(crate) struct HeldAnswer {
    /// The queue's proposed binding for this delivery attempt.
    pub(crate) hand: RuntimeBindingId,
    /// The unique client id of the steer, independent of the reusable card.
    pub(crate) message_id: QueueItemId,
    admission: Option<ContinueAdmission>,
    confirmed: AtomicBool,
    fallback_sent: AtomicBool,
}

impl HeldAnswer {
    /// Begins one attempt before either a steer or a fallback turn can run.
    pub(crate) fn new(
        hand: RuntimeBindingId,
        message_id: QueueItemId,
        admission: Option<ContinueAdmission>,
    ) -> Arc<Self> {
        Arc::new(Self {
            hand,
            message_id,
            admission,
            confirmed: AtomicBool::new(false),
            fallback_sent: AtomicBool::new(false),
        })
    }

    /// A registration waiting behind another send has not reached the wire.
    pub(crate) fn submitted(&self) -> bool {
        self.admission
            .as_ref()
            .is_none_or(ContinueAdmission::is_queued)
    }

    /// Cancellation after a possible fallback start is not a refusal.
    pub(crate) fn mark_fallback_sent(&self) {
        self.fallback_sent.store(true, Ordering::Release);
    }

    /// Only after the failed steer has relinquished this hand can the
    /// transport's queued state refer to the fallback, even before its reply.
    pub(crate) fn fallback_submitted(&self) -> bool {
        self.fallback_sent.load(Ordering::Acquire)
            || self
                .admission
                .as_ref()
                .is_some_and(ContinueAdmission::is_queued)
    }

    /// An exact provider echo resolves the hand even if later settlement fails.
    pub(crate) fn confirm(&self) {
        self.confirmed.store(true, Ordering::Release);
    }

    /// Whether this hand has already reached the provider.
    pub(crate) fn confirmed(&self) -> bool {
        self.confirmed.load(Ordering::Acquire)
    }
}

// A replacement drops the registration. A payer move permanently retires
// its proxy even when the same account returns on the very same connection.
struct AnswerRegistration {
    owner: Weak<ExternalServers>,
    proxy: Weak<CodexProxy>,
}

impl std::fmt::Debug for CodexAnswerTarget {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output
            .debug_struct("CodexAnswerTarget")
            .finish_non_exhaustive()
    }
}

impl CodexAnswerTarget {
    /// Capture the owner only while it still holds the resumed conversation.
    pub(super) fn capture(
        record: &CodexSessionRecord,
        connection: &CodexAppServerConnection,
        binding: CodexRunBinding,
        hand: RuntimeBindingId,
        message_id: QueueItemId,
        cancel: Option<CancellationToken>,
        dispatch: Option<ContinueDispatch>,
    ) -> Option<Arc<Self>> {
        let live = record.service.connection().ok()?;
        if !std::ptr::eq(live.as_ref(), connection) {
            return None;
        }
        let registration = if let Some(servers) = &record.daemon_tool_servers {
            Some(AnswerRegistration {
                owner: Arc::downgrade(&servers.external),
                proxy: Arc::downgrade(&servers.callback_tools.proxy),
            })
        } else {
            // Only a dedicated account's service can prove an unchanged
            // payer without a route that observes moves.
            if CodexConversationHome::of_service(record.service.home())
                == CodexConversationHome::Switching
            {
                return None;
            }
            None
        };
        let target = Self {
            service: Arc::clone(&record.service),
            inbound: record.inbound.clone(),
            connection: live,
            registration,
            publication: Weak::new(),
            hook_admission: Arc::clone(record.thread_settings.hook_admission.as_ref()?),
            account: record.provider_account_id.clone(),
            thread: record.thread_id.clone(),
            binding,
            answer: HeldAnswer::new(
                hand,
                message_id,
                dispatch.as_ref().map(ContinueDispatch::admission),
            ),
            dispatch,
            cancel,
        };
        target.matches(record).then(|| Arc::new(target))
    }

    /// Keep the checked login through queueing, even after the resume returns.
    pub(crate) fn guards<'a>(
        &'a self,
        turn_stop: Option<&'a CancellationToken>,
    ) -> Vec<&'a CancellationToken> {
        let mut guards = self.hook_admission.guards();
        // A fallback uses the hand's cancellation token as its run stop when present.
        guards.extend(self.cancel.as_ref());
        if let Some(stop) = turn_stop
            && self.cancel.as_ref() != Some(stop)
        {
            guards.push(stop);
        }
        guards
    }

    fn still_registered(&self) -> bool {
        if self
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return false;
        }
        self.registration.as_ref().is_none_or(|registration| {
            registration.owner.strong_count() != 0
                && registration.proxy.upgrade().is_some_and(|proxy| {
                    proxy
                        .origin()
                        .is_some_and(|(account, _)| account == &self.account)
                        && proxy.is_live()
                })
        })
    }

    /// Recheck the accepted binding before registering the steer or its fallback.
    pub(crate) fn matches(&self, record: &CodexSessionRecord) -> bool {
        !record.needs_hook_fork
            && record.binding_id.as_ref() == Some(&self.binding.binding_id)
            && record.lead_agent_id == self.binding.agent_id
            && record.session_id == self.binding.session_id
            && self.inbound.same_receiver(&record.inbound)
            && record.thread_id == self.thread
            && record.provider_account_id == self.account
            && Arc::ptr_eq(&self.service, &record.service)
            && self
                .registration
                .as_ref()
                .map(|registration| registration.owner.as_ptr())
                == record
                    .daemon_tool_servers
                    .as_ref()
                    .map(|servers| Arc::as_ptr(&servers.external))
            && self.still_registered()
            && self.hook_admission.verify(&self.service).is_ok()
            && self
                .service
                .serves_account_on(&self.account, &self.connection)
    }

    /// Reopen deliveries only after the session worker accepts the original owner.
    pub(crate) fn resume_run(&self, routes: &CodexRunRoutes, run_id: RunId) -> bool {
        routes.resume_run(run_id, &self.binding)
    }

    /// An answer that needs a new turn also requires current launch settings.
    pub(crate) fn hold(
        &self,
        dial: &Arc<CodexAppServerConnection>,
    ) -> Result<CodexTurnLease, CodexError> {
        let payer = self.service.hold_payer(&self.account, dial)?;
        self.check_owner(dial)?;
        Ok(payer)
    }

    /// Preserve the accepted turn for a steer or its give-back during a home change.
    /// Refuse a displaced dial, payer or registration.
    pub(crate) fn hold_steer(
        &self,
        dial: &Arc<CodexAppServerConnection>,
    ) -> Result<CodexTurnLease, CodexError> {
        let payer = self.service.hold_existing_payer(&self.account, dial)?;
        self.check_owner(dial)?;
        Ok(payer)
    }

    fn check_owner(&self, dial: &Arc<CodexAppServerConnection>) -> Result<(), CodexError> {
        if !Arc::ptr_eq(&self.connection, dial) || !self.still_registered() {
            return Err(CodexError::Transport {
                detail: "The Codex conversation changed before delivery.".to_owned(),
                cause: None,
            });
        }
        Ok(())
    }
}

/// What the answers' steers act through.
pub(crate) struct CodexAnswerSteerDependencies {
    /// The runs' routes, which bind a lead's deliveries again for the answers' own turn.
    pub(crate) run_routes: Arc<CodexRunRoutes>,
    /// Starts the answers' own turn.
    pub(crate) run_start: Arc<CodexRunStart>,
    /// The run engine's dispatch, which takes the failure of a lead the answers did not reach.
    pub(crate) dispatch: Arc<dyn InboundDispatch>,
    /// The run queue's intake of a continue the lead did not carry.
    pub(crate) continue_given_back: Arc<PortRegistration<Arc<dyn ContinueGivenBackListener>>>,
}

/// Sends each held lead's answers once its session's task runs.
pub(crate) struct CodexAnswerSteers {
    dependencies: CodexAnswerSteerDependencies,
}

impl CodexAnswerSteers {
    /// The steers acting through `dependencies`.
    pub(crate) fn new(dependencies: CodexAnswerSteerDependencies) -> Self {
        Self { dependencies }
    }

    /// Deliver off the session worker and record the actual recipient only after acceptance.
    pub(crate) async fn send(
        self: &Arc<Self>,
        steer: CodexAnswerSteer,
        inbound: &CodexSessionInboundSender,
        result: &mut DriverResumeResult,
    ) {
        let DriverResumeResult::Resumed {
            carried_continue, ..
        } = result
        else {
            return;
        };
        // Only this resume can submit the answer. A fallback already on the
        // wire can finish settling after this deadline on its original route.
        let run_id = steer.run_id;
        let answer = Arc::clone(&steer.target.answer);
        let deadline = inbound.answer_echo.remaining();
        *carried_continue = match tokio::time::timeout(deadline, self.deliver(steer, inbound)).await
        {
            _ if answer.confirmed() => Some(ContinueReceipt::Delivered(run_id)),
            Ok(receipt) => receipt,
            // The transport guard returns a cancelled, unqueued hand. An
            // already queued input can still be confirmed on the same receiver.
            Err(_) => Some(ContinueReceipt::Unconfirmed(run_id)),
        };
    }

    // Steers the answers into the lead's running continuation. Where that continuation ended
    // before the steer was sent, the lead's deliveries are bound to it again and a turn holding
    // Codex's continuation words and the answers is started instead; one that ended with the steer
    // sent ended its run, its answers given back, so nothing more is sent. A steer or a turn that
    // fails otherwise fails the lead's run with the failure and gives the answers back.
    async fn deliver(
        &self,
        steer: CodexAnswerSteer,
        inbound: &CodexSessionInboundSender,
    ) -> Option<ContinueReceipt> {
        let input = compose_codex_message_input(
            &CodexTurnMessage {
                text: steer.answer_text.clone(),
                skills: Vec::new(),
                attachments: Vec::new(),
            },
            &[],
        );
        let registered = call_codex_session(inbound, |reply| CodexSessionCall::RegisterSteer {
            run_id: steer.run_id,
            target: Some(crate::intervention::CodexSteerTarget::Turn(
                steer.turn_id.clone(),
            )),
            held: Some(Arc::clone(&steer.target)),
            message_id: steer.target.answer.message_id,
            content: CodexSteerContent::HeldAnswer,
            reply,
        })
        .await;
        let steered = match registered {
            Ok(Ok(send)) => {
                let mut pending = PendingSteer(Some(&steer));
                let result =
                    send_registered_codex_steer(inbound, send, std::future::ready(Ok(input))).await;
                pending.0 = None;
                result
            }
            Ok(Err(error)) => Err(error),
            Err(_) => return None,
        };
        let failed = match steered {
            Ok(_) if steer.target.answer.confirmed() => {
                return Some(ContinueReceipt::Delivered(steer.run_id));
            }
            Ok(_) => return Some(ContinueReceipt::Unconfirmed(steer.run_id)),
            Err(DriverError::Unanswered(_)) => {
                return Some(ContinueReceipt::Unconfirmed(steer.run_id));
            }
            Err(DriverError::SteerTurnEnded(_)) => {
                let is_owed =
                    call_codex_session(inbound, |reply| CodexSessionCall::TakeAnswerTurnOwed {
                        turn_id: steer.turn_id.clone(),
                        run_id: steer.run_id,
                        target: Arc::clone(&steer.target),
                        reply,
                    })
                    .await;
                match is_owed {
                    Ok(true) => match self.start_answer_turn(&steer, inbound).await {
                        _ if steer.target.answer.confirmed() => {
                            return Some(ContinueReceipt::Delivered(steer.run_id));
                        }
                        _ if steer.target.answer.fallback_submitted() => {
                            return Some(ContinueReceipt::Unconfirmed(steer.run_id));
                        }
                        Ok(()) | Err(CodexError::Unanswered { .. }) => {
                            return Some(ContinueReceipt::Unconfirmed(steer.run_id));
                        }
                        Err(error) => error,
                    },
                    Ok(false) => return None,
                    Err(error) => error,
                }
            }
            Err(error) => CodexError::Driver(error),
        };
        if let Ok(_payer) = steer.target.hold_steer(&steer.target.connection)
            && steer.target.inbound.same_receiver(inbound)
            && self
                .dependencies
                .run_routes
                .binding_for(steer.run_id)
                .as_ref()
                == Some(&steer.target.binding)
        {
            self.fail_undelivered(&steer, inbound, &failed).await;
        }
        None
    }

    // Fails the lead's run as a provider failure with `failed`, its route let go as a failed turn's
    // is, and tells the queue the answers did not reach it, so it gives them back.
    async fn fail_undelivered(
        &self,
        steer: &CodexAnswerSteer,
        inbound: &CodexSessionInboundSender,
        failed: &CodexError,
    ) {
        fail_codex_run(
            &*self.dependencies.dispatch,
            steer.run_id,
            steer.target.binding.binding_id.clone(),
            ANSWERS_UNDELIVERED_FAILURE,
            None,
            failed,
        )
        .await;
        self.dependencies
            .run_routes
            .forget_delivery(steer.run_id, Some(&steer.target.binding));
        if let Some(listener) = self.dependencies.continue_given_back.port() {
            listener.continue_given_back(
                inbound.session_id(),
                steer.run_id,
                &steer.target.answer.hand,
            );
        }
    }

    // Starts the lead's turn holding Codex's continuation words and the answers, its deliveries
    // bound to it again. Fails as the start fails.
    async fn start_answer_turn(
        &self,
        steer: &CodexAnswerSteer,
        inbound: &CodexSessionInboundSender,
    ) -> Result<(), CodexError> {
        let turn = CodexTurnRequest {
            held_target: Some(Arc::clone(&steer.target)),
            messages: vec![CodexTurnMessage {
                text: format!("{CODEX_CONTINUATION_TEXT}\n\n{}", steer.answer_text),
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
        self.dependencies
            .run_start
            .start_turn(
                inbound,
                steer.run_id,
                steer.target.binding.binding_id.clone(),
                turn,
                steer.target.cancel.clone(),
                &CodexTurnEndDeadline::new(CODEX_TURN_START_TIMEOUT),
            )
            .await
    }
}

#[cfg(test)]
mod tests;
