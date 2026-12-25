//! A requested restart carries answers only to the actor that owned this
//! conversation when the restart began. An abandoned wait takes its claim back.

use std::sync::Arc;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::session_control::DriverResumeResult;
use tokio::sync::oneshot;

use super::{CodexServiceRecovery, never_left};
use crate::service::supervisor::{CodexService, CodexServiceId};
use crate::session::errors::CodexError;
use crate::session::establishment::continuation::CodexHeldLeadContinue;
use crate::session::inbound::CodexSessionInboundSender;
use crate::session::slots::{CodexRecoveryGeneration, no_live_session_refusal};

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

impl CodexServiceRecovery {
    /// Restart the session on its current service, waiting for the service's
    /// own recovery when it was down. A session without a live record needs
    /// an ordinary resume. A displaced queue cannot accept an earlier restart.
    pub(crate) async fn restart_for_person(
        &self,
        service: &Arc<CodexService>,
        session_id: SessionId,
        mut held: Option<CodexHeldLeadContinue>,
    ) -> Result<Option<DriverResumeResult>, CodexError> {
        let inbound = service
            .attached_sessions()
            .into_iter()
            .find(|sender| sender.session_id() == session_id);
        let _withdraw = held
            .as_ref()
            .map(|answers| answers.cancel.clone().drop_guard());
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
                waits.push(RestartWait {
                    key: Arc::clone(&key),
                    inbound: source.clone(),
                    generation: None,
                    answer,
                    held: held.take(),
                });
                let claim = Waiting {
                    recovery: self,
                    service: service.id(),
                    key,
                };
                Some((replied, claim))
            } else {
                None
            }
        };
        let start = service
            .restart_after_crash_loop(service.dependencies().startup_timeout)
            .await;
        if let Some((replied, claim)) = waiting {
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
            return replied.await.map(Some).map_err(|_| {
                start
                    .err()
                    .unwrap_or_else(|| no_live_session_refusal(session_id))
            });
        }
        start?;
        let Some(inbound) = inbound else {
            return Ok(None);
        };
        self.resume_session(service, &inbound, never_left(), None, held)
            .await
            .map(Some)
            .ok_or_else(|| no_live_session_refusal(session_id))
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
