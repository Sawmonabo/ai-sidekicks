//! A standalone move starts a daemon turn without creating a queue message.

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::FutureExt as _;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::run_control::InterruptRunRequest;
use sidekicks_provider::hand_over::brief::frame::ComposedBrief;
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::run::start_request::DaemonTurnStartRequest;

use super::{DriverOpening, NotPlaced, Placed, QueueAdmission};
use crate::agent_switch::{HandOverDelivery, RunTarget, finish_opening};
use crate::provider_session::hand_over::RecoveryHandOver;

impl QueueAdmission {
    /// Starts a daemon turn carrying just the brief. A delivered brief settles the move
    /// even if the engine fails to record the run after the driver call.
    pub async fn send_hand_over(
        self: &Arc<Self>,
        session_id: SessionId,
        target: RunTarget,
        brief: Arc<ComposedBrief>,
        recovery: Option<RecoveryHandOver>,
    ) -> Result<HandOverDelivery, Box<dyn Error + Send + Sync>> {
        let provider = target.lead.binding.provider_name.clone();
        let driver = self.deps.providers.lookup(&provider)?;
        let execution_posture = self
            .deps
            .provider_sessions
            .read_execution_posture(session_id, target.account.clone(), Some(&target))
            .await?;
        let mut opening = DriverOpening::for_brief();
        if let Some(claim) = &recovery {
            opening.id = claim.request.message_id()?;
        }
        let start_driver = Arc::clone(&driver);
        let admission = Arc::clone(self);
        // A standalone turn has no queue item to carry its delivery through a failed write.
        let delivered = Arc::new(AtomicBool::new(false));
        let receipt = Arc::clone(&delivered);
        let run = RunHost::start_daemon_turn(
            self.deps.engine.as_ref(),
            DaemonTurnStartRequest {
                session_id,
                provider,
                admitted_provider_account_id: target.account.clone(),
                execution_posture,
                is_provider_started: false,
                start_turn: Box::new(move |run_id| {
                    let receipt = Arc::clone(&receipt);
                    let admission = Arc::clone(&admission);
                    let driver = Arc::clone(&start_driver);
                    let target = target.clone();
                    let brief = Arc::clone(&brief);
                    let opening = opening.clone();
                    let recovery = recovery.clone();
                    async move {
                        match admission
                            .take_place(
                                &target.lead.binding.provider_name,
                                target.account.clone(),
                                Some(&target),
                                driver.as_ref(),
                                session_id,
                                run_id,
                            )
                            .await?
                        {
                            Placed::Admitted => {}
                            Placed::Released | Placed::TimedOut => {
                                return Err(
                                    Box::new(NotPlaced { run_id }) as Box<dyn Error + Send + Sync>
                                );
                            }
                        }
                        let started = admission
                            .start_driver(
                                session_id,
                                run_id,
                                driver,
                                opening,
                                Some((&target, Some(&brief))),
                                recovery.as_ref(),
                            )
                            .await;
                        receipt.store(started.is_ok(), Ordering::Release);
                        finish_opening(session_id, None, true, started).await
                    }
                    .boxed()
                }),
                interrupt_turn: Box::new(move |run_id| {
                    let driver = Arc::clone(&driver);
                    async move {
                        driver
                            .interrupt_run(InterruptRunRequest {
                                run_id,
                                reason: None,
                            })
                            .await?;
                        Ok(())
                    }
                    .boxed()
                }),
            },
        )
        .await;
        match run {
            Ok(_) => Ok(HandOverDelivery::Started),
            Err(error) if delivered.load(Ordering::Acquire) => {
                Ok(HandOverDelivery::FailedAfterDelivery(error))
            }
            Err(error) => Err(error),
        }
    }
}
