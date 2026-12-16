//! A provider move carries only the history the target conversation lacks. Its first turn
//! decides which terminal event to append, under the same compare-and-set as an in-place change.

use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingContinuity, AgentBindingSwitchDisposition, AgentBindingSwitchFailureReason,
    AgentProviderBindingChangedPayload, BriefContinuity, SwitchId,
};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_provider::driver::session_control::ExportHandoverBriefParams;
use sidekicks_provider::hand_over::brief::frame::ComposedBrief;
use sidekicks_provider::runtime_binding::store::{RuntimeBinding, mint_runtime_binding_id};
use sidekicks_queue::agent_switch::{
    AgentSwitchBoundary, RunHandOver, RunTarget, SettledRunBinding,
};
use sidekicks_session::agents::projection::{AgentRow, StoredPendingSwitch};
use sidekicks_session::run::agent::SessionLead;

use super::apply::SwitchSettlement;
use super::{ProviderSwitchError, ProviderSwitches};
use crate::hand_over::brief::{compose_hand_over_brief, export_hand_over_brief};

/// The old row and the destination whose first turn will settle this move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingHandOver {
    pub(super) row: AgentRow,
    pending: StoredPendingSwitch,
    pub(super) target: RunTarget,
    pub(super) brief: Arc<ComposedBrief>,
}

impl ProviderSwitches {
    /// Exports the old conversation once. Failure clears only this pending switch.
    pub(super) async fn prepare_hand_over(
        &self,
        row: AgentRow,
        pending: StoredPendingSwitch,
        previous: RuntimeBinding,
        target: RunTarget,
        window: u64,
    ) -> Result<SwitchSettlement, ProviderSwitchError> {
        let brief = self.compose_brief(&row, previous, &target, window).await;
        match brief {
            Ok(brief) => Ok(SwitchSettlement::Brief(Box::new(PendingHandOver {
                row,
                pending,
                target,
                brief: Arc::new(brief),
            }))),
            Err(error) => {
                tracing::warn!(session_id = %row.session_id, error = &*error,
                    "the provider could not prepare the hand-over brief");
                self.settle_failed(
                    &row,
                    &pending,
                    AgentBindingSwitchFailureReason::TargetUnstartable,
                    None,
                )
                .await
            }
        }
    }

    async fn compose_brief(
        &self,
        row: &AgentRow,
        previous: RuntimeBinding,
        target: &RunTarget,
        window: u64,
    ) -> Result<ComposedBrief, Box<dyn Error + Send + Sync>> {
        let session_id = row.session_id;
        let driver = self.providers.lookup(&row.binding.provider_name)?;
        let resume = self
            .sessions
            .compose_resume(
                session_id,
                &previous,
                mint_runtime_binding_id(),
                Some(SessionLead {
                    agent_id: row.agent_id,
                    binding: row.binding.clone(),
                }),
            )
            .await?;
        let after = self
            .transcripts
            .last_move_from(
                session_id,
                row.agent_id,
                target.lead.binding.provider_name.clone(),
            )
            .await?;
        let export = export_hand_over_brief(
            driver.as_ref(),
            &self.transcripts,
            ExportHandoverBriefParams {
                session_id,
                binding_id: previous.id,
                resume: resume.params,
            },
            after,
        )
        .await?;
        Ok(compose_hand_over_brief(
            &self.transcripts,
            &self.git,
            session_id,
            &export,
            window,
            after,
        )
        .await?)
    }

    /// Appends a loss-bearing change only after delivery. A superseding switch keeps its row.
    pub(super) async fn finish_hand_over(
        &self,
        hand_over: &PendingHandOver,
        delivered: bool,
    ) -> Result<SwitchSettlement, ProviderSwitchError> {
        let PendingHandOver {
            row,
            pending,
            target,
            brief,
        } = hand_over;
        let hold = self.locks.acquire(row.agent_id).await;
        if !delivered {
            let settled = self
                .settle_failed(
                    row,
                    pending,
                    AgentBindingSwitchFailureReason::TargetUnstartable,
                    None,
                )
                .await?;
            drop(hold);
            self.sessions
                .close_failed_hand_over(row.session_id, &target.lead.binding.provider_name)
                .await
                .map_err(|error| ProviderSwitchError::Close(Box::new(error)))?;
            return Ok(settled);
        }
        let switch_id = pending.switch.switch_id.clone();
        let changed =
            SessionEvent::AgentProviderBindingChanged(AgentProviderBindingChangedPayload {
                switch_id: switch_id.clone(),
                declared_losses: brief.declared_losses.clone(),
                continuity: AgentBindingContinuity::Brief,
                session_id: row.session_id,
                agent_id: row.agent_id,
                actor: pending.actor.clone(),
                from: row.binding.clone(),
                to: target.lead.binding.clone(),
                landed_provider_account_id: target.account.clone(),
            });
        if !self
            .commit_settlement(row.session_id, row.agent_id, &switch_id, &changed, None)
            .await?
        {
            return Ok(SwitchSettlement::Abandoned);
        }
        Ok(SwitchSettlement::Settled {
            target: None,
            disposition: Box::new(AgentBindingSwitchDisposition::Degraded {
                switch_id,
                continuity: BriefContinuity::Value,
                declared_losses: brief.declared_losses.clone(),
            }),
        })
    }
}

impl AgentSwitchBoundary for ProviderSwitches {
    fn settle_before_run(
        self: Arc<Self>,
        agent_id: AgentId,
        switch_id: SwitchId,
        mut admitted: RunTarget,
    ) -> BoxFuture<'static, Result<SettledRunBinding, Box<dyn Error + Send + Sync>>> {
        async move {
            let result = {
                let _hold = self.interrupts.acquire(agent_id).await;
                self.settle(agent_id, switch_id).await?
            };
            match result {
                SwitchSettlement::Brief(hand_over) => {
                    let hand_over = Arc::<PendingHandOver>::from(hand_over);
                    Ok(SettledRunBinding {
                        target: hand_over.target.clone(),
                        hand_over: Some(Arc::new(RunHandOver::new(
                            Arc::clone(&hand_over.brief),
                            Box::new(move |delivered| {
                                let switches = Arc::clone(&self);
                                let hand_over = Arc::clone(&hand_over);
                                async move {
                                    switches.finish_hand_over(&hand_over, delivered).await?;
                                    Ok(())
                                }
                                .boxed()
                            }),
                        ))),
                    })
                }
                SwitchSettlement::Settled { target, .. } => Ok(SettledRunBinding {
                    target: target.map_or(admitted, |target| *target),
                    hand_over: None,
                }),
                SwitchSettlement::Abandoned => {
                    let row = self.read_row(agent_id).await?;
                    if row.binding.provider_name != admitted.lead.binding.provider_name {
                        admitted.account = self.landing(&row, &row.binding).await?.1;
                    }
                    admitted.lead.binding = row.binding;
                    Ok(SettledRunBinding {
                        target: admitted,
                        hand_over: None,
                    })
                }
            }
        }
        .boxed()
    }
}
