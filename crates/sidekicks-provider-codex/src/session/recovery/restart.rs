//! A requested restart carries answers only to the actor that owned this
//! conversation when the restart began. An abandoned wait takes its claim back.

use std::sync::Arc;

use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::session_control::{DriverResumeResult, ResumeSessionParams};
use tokio::sync::oneshot;

use super::{CodexServiceRecovery, ResumeSource};
use crate::goals::check_goal_before_resume;
use crate::service::supervisor::{CodexService, CodexServiceId};
use crate::session::calls::call_codex_session;
use crate::session::errors::CodexError;
use crate::session::establishment::continuation::CodexHeldLeadContinue;
use crate::session::establishment::mcp_read::CodexCall;
use crate::session::inbound::{CodexSessionCall, CodexSessionInboundSender};
use crate::session::slots::{CodexRecoveryGeneration, CodexSessionClaim, no_live_session_refusal};
use crate::transport::connection::CodexAppServerConnection;

/// One waiting caller. Recovery may take its answers at most once.
pub(super) struct RestartWait {
    key: Arc<()>,
    pub(super) inbound: CodexSessionInboundSender,
    pub(super) generation: Option<CodexRecoveryGeneration>,
    pub(super) answer: oneshot::Sender<DriverResumeResult>,
    pub(super) held: Option<CodexHeldLeadContinue>,
}

struct Waiting<'a> {
    recovery: &'a CodexServiceRecovery,
    service: CodexServiceId,
    key: Arc<()>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut state = self.recovery.lock();
        if let Some(waits) = state.restart_waits.get_mut(&self.service) {
            waits.retain(|wait| !Arc::ptr_eq(&wait.key, &self.key));
            if waits.is_empty() {
                state.restart_waits.remove(&self.service);
            }
        }
    }
}

fn held_answers(params: &ResumeSessionParams) -> Option<CodexHeldLeadContinue> {
    Some(CodexHeldLeadContinue {
        held_run_continue: params.held_run_continue.clone()?,
        hand: params.binding_id.clone(),
        thread: params.resume_handle.clone(),
        account: params.provider_account_id.clone(),
        cancel: tokio_util::sync::CancellationToken::new(),
        live_runs: params.live_runs.clone(),
        agent_id: params.agent_id,
    })
}

impl CodexServiceRecovery {
    /// Restart the session on its current service, waiting for the service's
    /// own recovery when it was down. A session without a live record needs
    /// an ordinary resume. A displaced queue cannot accept an earlier restart.
    pub(crate) async fn restart_for_person(
        &self,
        service: &Arc<CodexService>,
        params: &ResumeSessionParams,
    ) -> Result<Option<DriverResumeResult>, CodexError> {
        let session_id = params.session_id;
        let original = service.connection();
        let inbound = service
            .attached_sessions()
            .into_iter()
            .find(|sender| sender.session_id() == session_id);

        let waiting = {
            let mut state = self.lock();
            if let Some(source) = &inbound
                && state
                    .held_by_crash_loop
                    .get(&service.id())
                    .is_some_and(|sessions| sessions.contains(&session_id))
            {
                let waits = state.restart_waits.entry(service.id()).or_default();
                if waits.iter().any(|wait| wait.inbound.same_receiver(source)) {
                    return Err(no_live_session_refusal(session_id));
                }
                let (answer, replied) = oneshot::channel();
                let key = Arc::new(());
                let held = held_answers(params);
                let withdraw = held
                    .as_ref()
                    .map(|answers| answers.cancel.clone().drop_guard());
                waits.push(RestartWait {
                    key: Arc::clone(&key),
                    inbound: source.clone(),
                    generation: None,
                    answer,
                    held,
                });
                let claim = Waiting {
                    recovery: self,
                    service: service.id(),
                    key,
                };
                Some((replied, claim, withdraw))
            } else {
                None
            }
        };
        let start = service
            .restart_after_crash_loop(service.dependencies().startup_timeout)
            .await;
        if let Some((replied, claim, _withdraw)) = waiting {
            // The service can come up and go down before the caller sees
            // the watch change. Once recovery has taken this wait, only its
            // actual receipt can settle the hand, regardless of startup.
            let withdrawn = {
                let mut state = self.lock();
                let waits = state.restart_waits.get_mut(&service.id());
                if let Some(waits) = waits
                    && let Some(at) = waits.iter().position(|wait| {
                        Arc::ptr_eq(&wait.key, &claim.key)
                            && (start.is_err() || wait.generation.is_none())
                    })
                {
                    waits.swap_remove(at);
                    true
                } else {
                    false
                }
            };
            if withdrawn {
                start?;
                return Err(no_live_session_refusal(session_id));
            }
            return replied.await.map(Some).map_err(|error| {
                start.err().unwrap_or_else(|| {
                    CodexError::Driver(
                        session_process_unavailable(session_id)
                            .with_source(error)
                            .into(),
                    )
                })
            });
        }
        start?;
        let Some(inbound) = inbound else {
            return Ok(None);
        };
        let claim = self
            .dependencies
            .slots
            .claim_establishing(session_id)
            .await?;
        self.resume_live(claim, &inbound, params, Some((service, original?)))
            .await
            .map(Some)
    }

    /// A live Continue or Restart must leave the original subscription and
    /// commands in place if the conversation cannot be safely resumed.
    pub(crate) async fn resume_live(
        &self,
        claim: CodexSessionClaim<'_>,
        inbound: &CodexSessionInboundSender,
        params: &ResumeSessionParams,
        selected: Option<(&Arc<CodexService>, Arc<CodexAppServerConnection>)>,
    ) -> Result<DriverResumeResult, CodexError> {
        let changed = || no_live_session_refusal(params.session_id);
        if !claim.live().is_some_and(|live| live.same_receiver(inbound)) {
            return Err(changed());
        }
        let current = call_codex_session(inbound, |reply| CodexSessionCall::ReadSession {
            thread_id: None,
            reply,
        })
        .await?;
        let service = current.service;
        let dial = current.connection?;
        if current.thread_id != params.resume_handle
            || current.provider_account_id != params.provider_account_id
            || selected.is_some_and(|(original, connection)| {
                !Arc::ptr_eq(original, &service) || !Arc::ptr_eq(&connection, &dial)
            })
            || !service.registered_on(inbound, &current.thread_id)
            || service.is_coming_back()
        {
            return Err(changed());
        }
        {
            let call = CodexCall::new(&service, &params.provider_account_id, &dial)?;
            let _payer = call.hold()?;
            check_goal_before_resume(&service, &dial, &current.thread_id).await?;
            call.check()?;
        }
        let held = held_answers(params);
        let _withdraw = held
            .as_ref()
            .map(|answers| answers.cancel.clone().drop_guard());
        let mut outcome = self
            .resume_claimed(&service, inbound, ResumeSource::Live(dial), held, None)
            .await
            .ok_or_else(changed)?;
        if let Some(refusal) = outcome.kept_refusal.take() {
            // The goal changed after preflight. Release only the provisional cursor.
            self.record_relaunch(&service, params.session_id, outcome.result)
                .await;
            return Err(CodexError::Driver(refusal));
        }
        Ok(self.settle_resumed(&service, inbound, claim, outcome).await)
    }

    pub(super) fn take_restart_wait(
        &self,
        service: &CodexService,
        generation: CodexRecoveryGeneration,
        inbound: &CodexSessionInboundSender,
    ) -> Option<RestartWait> {
        let mut state = self.lock();
        let waits = state.restart_waits.get_mut(&service.id())?;
        let at = waits.iter().position(|wait| {
            wait.generation == Some(generation)
                && wait.inbound.same_receiver(inbound)
                && !wait.answer.is_closed()
        })?;
        Some(waits.swap_remove(at))
    }
}
