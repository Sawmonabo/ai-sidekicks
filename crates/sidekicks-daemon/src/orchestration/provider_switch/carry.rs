//! A provider move carries only the history the target conversation lacks. Its first turn
//! decides which terminal event to append, under the same compare-and-set as an in-place change.

use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingChangeSource, AgentBindingContinuity, AgentBindingSwitchDisposition,
    AgentBindingSwitchFailureReason, AgentProviderBindingChangedPayload, BriefContinuity, SwitchId,
};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::run::control::AgentRunRecoveryRequestedPayload;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::session_control::ExportHandoverBriefParams;
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_provider::hand_over::brief::frame::ComposedBrief;
use sidekicks_provider::runtime_binding::store::{RuntimeBinding, mint_runtime_binding_id};
use sidekicks_queue::agent_switch::{
    AgentSwitchBoundary, RunHandOver, RunTarget, SettledRunBinding,
};
use sidekicks_session::agents::hand_over::store_hand_over_brief;
use sidekicks_session::agents::projection::{AgentRow, StoredPendingSwitch, switch_failed_after};
use sidekicks_session::run::agent::{RunAgentReader, SessionLead};
use sidekicks_session::run::stored_leg::read_agent_leg;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;

use super::apply::SwitchSettlement;
use super::{ProviderSwitchError, ProviderSwitches};
use crate::hand_over::brief::export_hand_over_brief;

/// The old row and the destination whose first turn will settle this move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingHandOver {
    pub(super) row: AgentRow,
    pub(super) pending: StoredPendingSwitch,
    pub(super) target: RunTarget,
    pub(super) brief: Arc<ComposedBrief>,
}

/// Keep the original agent on the same binding until the first delivery has settled.
pub(crate) struct RecoveryBrief<'a> {
    /// The original conversation, still guarded when the destination opens.
    pub(crate) source: RuntimeBinding,
    /// A fresh conversation on the original payer.
    pub(crate) target: RunTarget,
    /// The brief read from the original.
    pub(crate) brief: Arc<ComposedBrief>,
    _hold: KeyHold<'a, AgentId>,
}

impl ProviderSwitches {
    /// Prepares the same brief as a provider move, keeping the agent's current account. The
    /// incomplete conversation must never be resumed as the destination of this hand-over.
    pub(crate) async fn recovery_brief(
        &self,
        question: &AgentRunRecoveryRequestedPayload,
    ) -> Result<RecoveryBrief<'_>, Box<dyn Error + Send + Sync>> {
        let session_id = question.session_id;
        let run_id = question.run_id;
        let row = self
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, Box<dyn Error + Send + Sync>>(
                    RunAgentReader::new(reader).read_agent_binding(&session_id, &run_id)?,
                )
            })
            .await?;
        // A provider move can itself encounter recovery while holding this lock.
        let hold = self
            .locks
            .try_acquire(row.agent_id)
            .map_err(|_wait| "A provider change is already in progress.")?;
        if row.pending_switch.is_some() || self.read_row(row.agent_id).await? != row {
            return Err("The lead changed during recovery.".into());
        }
        let (previous, account) = self.landing(&row, &row.binding).await?;
        let previous = previous
            .filter(|leg| leg.run_id == run_id && row.binding.provider_name == question.provider)
            .ok_or("the agent no longer has the conversation awaiting recovery")?;
        self.providers
            .lookup(&question.provider)?
            .require_leg_writer(session_id, &previous, WriterRead::Current)
            .await?;
        let window = row.binding.larger_window.map_or(0, SafeInt::get);
        let target = RunTarget {
            is_fresh: true,
            lead: SessionLead {
                agent_id: row.agent_id,
                binding: row.binding.clone(),
            },
            account,
        };
        let brief = self.compose_brief(&row, &previous, &target, window).await?;
        Ok(RecoveryBrief {
            _hold: hold,
            source: previous,
            target,
            brief: Arc::new(brief),
        })
    }

    /// Exports the old conversation once. Failure clears only this pending switch.
    pub(super) async fn prepare_hand_over(
        &self,
        row: AgentRow,
        pending: StoredPendingSwitch,
        previous: RuntimeBinding,
        target: RunTarget,
        window: u64,
    ) -> Result<SwitchSettlement, ProviderSwitchError> {
        let brief = self.compose_brief(&row, &previous, &target, window).await;
        match brief {
            Ok(brief) => Ok(SwitchSettlement::Brief(Box::new(PendingHandOver {
                row,
                pending,
                target,
                brief: Arc::new(brief),
            }))),
            Err(error) => {
                tracing::warn!(
                    session_id = %row.session_id,
                    error = &RedactedError::new(error.as_ref()) as &(dyn Error + 'static),
                    "the provider could not prepare the hand-over brief"
                );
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
        previous: &RuntimeBinding,
        target: &RunTarget,
        window: u64,
    ) -> Result<ComposedBrief, Box<dyn Error + Send + Sync>> {
        let session_id = row.session_id;
        let driver = self.providers.lookup(&row.binding.provider_name)?;
        let resume = self
            .sessions
            .compose_resume(
                session_id,
                previous,
                mint_runtime_binding_id(),
                SessionLead {
                    agent_id: row.agent_id,
                    binding: row.binding.clone(),
                },
            )
            .await?;
        let after = if target.is_fresh {
            None
        } else {
            self.transcripts
                .last_move_from(
                    session_id,
                    row.agent_id,
                    target.lead.binding.provider_name.clone(),
                )
                .await?
        };
        Ok(Box::pin(export_hand_over_brief(
            driver.as_ref(),
            &self.transcripts,
            ExportHandoverBriefParams {
                session_id,
                binding_id: previous.id.clone(),
                resume: resume.params,
            },
            after,
            &self.git,
            self.providers
                .descriptor(&target.lead.binding.provider_name)?,
            window,
        ))
        .await?)
    }

    /// The sender holds the agent's lock from the last check through this settlement.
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
        if !delivered {
            let settled = self
                .settle_failed(
                    row,
                    pending,
                    AgentBindingSwitchFailureReason::TargetUnstartable,
                    None,
                )
                .await?;
            if matches!(settled, SwitchSettlement::Abandoned) {
                return Ok(settled);
            }
            self.sessions
                .close_failed_hand_over(row.session_id, &target.lead.binding.provider_name)
                .await
                .map_err(|error| ProviderSwitchError::Close(Box::new(error)))?;
            return Ok(settled);
        }
        let switch_id = pending.switch.switch_id.clone();
        // Delivery has already happened. Record the actual leg even if the provider's
        // default changed again after the destination opened.
        let landed_provider_account_id = read_agent_leg(
            &self.pool,
            &*self.read_damaged_from_sequence,
            row.session_id,
            row.agent_id,
            target.lead.binding.provider_name.clone(),
        )
        .await?
        .map_or_else(
            || target.account.clone(),
            |leg| leg.spawn_config.provider_account_id,
        );
        let changed =
            SessionEvent::AgentProviderBindingChanged(AgentProviderBindingChangedPayload {
                scratch_lead: None,
                inherited_from_parent: None,
                switch_id: switch_id.clone(),
                source: AgentBindingChangeSource::Selection,
                declared_losses: brief.declared_losses.clone(),
                continuity: AgentBindingContinuity::Brief,
                session_id: row.session_id,
                agent_id: row.agent_id,
                actor: pending.actor.clone(),
                from: row.binding.clone(),
                to: target.lead.binding.clone(),
                landed_provider_account_id,
                previous_landed_provider_account_id: None,
                hand_over_brief_bytes: Some(SafeInt::from_usize(brief.text.len())),
            });
        if !self
            .commit_settlement(
                row.session_id,
                row.agent_id,
                pending,
                &changed,
                store_hand_over_brief(&row.session_id, &switch_id, &brief.text),
                None,
            )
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

    // An immediate switch may have settled while admission waited for its interrupt. A
    // cancellation clears the pending choice without recording a failed switch.
    async fn failed_before_admission(
        &self,
        row: &AgentRow,
        switch_id: SwitchId,
    ) -> Result<bool, ProviderSwitchError> {
        let session_id = row.session_id;
        let agent_id = row.agent_id;
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session_id, None);
        self.pool
            .read(ReadLength::Short, move |reader| {
                Ok(switch_failed_after(
                    reader,
                    &session_id,
                    &agent_id,
                    &switch_id,
                    -1,
                    bound,
                )?)
            })
            .await
    }
}

impl AgentSwitchBoundary for ProviderSwitches {
    fn switch_locks(&self) -> &KeyedLock<AgentId> {
        &self.locks
    }

    fn settle_before_run(
        self: Arc<Self>,
        agent_id: AgentId,
        mut switch_id: SwitchId,
        mut admitted: RunTarget,
    ) -> BoxFuture<'static, Result<SettledRunBinding, Box<dyn Error + Send + Sync>>> {
        async move {
            let interrupt = self.interrupts.acquire(agent_id).await;
            loop {
                let target = match self
                    .settle(agent_id, switch_id.clone(), Some(&admitted))
                    .await?
                {
                    SwitchSettlement::Brief(hand_over) => {
                        drop(interrupt);
                        let hand_over = Arc::<PendingHandOver>::from(hand_over);
                        return Ok(SettledRunBinding {
                            target: hand_over.target.clone(),
                            hand_over: Some(Arc::new(RunHandOver::new(
                                hand_over.pending.switch.switch_id.clone(),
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
                        });
                    }
                    SwitchSettlement::Settled { target, .. } => target.map(|target| *target),
                    SwitchSettlement::Abandoned => {
                        let _hold = self.locks.acquire(agent_id).await;
                        let row = self.read_row(agent_id).await?;
                        if let Some(replacement) = row.pending_switch {
                            switch_id = replacement.switch.switch_id;
                            continue;
                        }
                        if self.failed_before_admission(&row, switch_id).await? {
                            None
                        } else {
                            let before = &admitted.lead.binding;
                            if row.binding.provider_name != before.provider_name
                                || row.binding.provider_account_id != before.provider_account_id
                            {
                                admitted.account = self.landing(&row, &row.binding).await?.1;
                            }
                            admitted.lead.binding = row.binding;
                            Some(admitted)
                        }
                    }
                };
                return Ok(SettledRunBinding {
                    target: target.ok_or("the requested switch could not be applied")?,
                    hand_over: None,
                });
            }
        }
        .boxed()
    }
}
