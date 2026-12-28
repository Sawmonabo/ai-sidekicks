//! A switch rechecks its target under the agent's lock. An in-place change commits immediately.
//! A move with history waits for its first turn to carry the hand-over brief.

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingChangeSource, AgentBindingContinuity, AgentBindingSwitchAccountState,
    AgentBindingSwitchDisposition, AgentBindingSwitchFailureReason, AgentBindingSwitchTarget,
    AgentProviderBindingChangeFailedPayload, AgentProviderBindingChangedPayload,
    EffortToggleSelection, InPlaceContinuity, SwitchId,
};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::controls::methods::SessionMode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_provider::account::resolver::{current_account_guard, registered_account_guard};
use sidekicks_provider::driver::binding_switch::{
    CheckedBindingSwitch, check_binding_switch, target_binding,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::ListModelsParams;
use sidekicks_provider::driver::error_causes::{ProviderAxis, ProviderAxisInvalid};
use sidekicks_provider::driver::session_control::{PermissionCheck, conversation_key};
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_provider::runtime_binding::store::{RuntimeBinding, write_output_speed};
use sidekicks_queue::agent_switch::RunTarget;
use sidekicks_queue::provider_session::controls::{ModelReview, NoticeWriteError};
use sidekicks_queue::provider_session::errors::ProviderSessionError;
use sidekicks_session::agents::projection::{AgentRow, StoredPendingSwitch, clear_pending_switch};
use sidekicks_session::console_state::read_session_mode;
use sidekicks_session::run::agent::{SessionLead, replace_provider_model};
use sidekicks_session::run::stored_leg::{read_agent_leg, returning_payer, runtime_payer_guard};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};
use sidekicks_store::events::session::read::session_read_bound;

use super::carry::PendingHandOver;
use super::{ProviderSwitchError, ProviderSwitches, selects_model};
use crate::orchestration::binding_switch::account_state_of;

// Where the compare-and-set on the switch id sits in a settlement's write.
const SWITCH_STANDS_INDEX: usize = 0;

/// What settling a pending switch came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SwitchSettlement {
    /// The switch left the agent's row before it settled, replaced or canceled; nothing was
    /// written and no terminal event records it.
    Abandoned,
    /// A move awaits its brief's first delivery on the target conversation.
    Brief(Box<PendingHandOver>),
    /// A terminal event with the exact account accepted by a successful move.
    Settled {
        /// What the caller sees.
        disposition: Box<AgentBindingSwitchDisposition>,
        /// The destination for a run that still needs to open.
        target: Option<Box<RunTarget>>,
    },
}

/// The actual payer and the conversation that fixed it, if one exists. Neither
/// changes a saved choice to follow the provider's current account.
#[derive(PartialEq, Eq)]
pub(super) struct SwitchLanding {
    conversation: Option<sidekicks_contracts::agent::definition::binding::ProviderToken>,
    leg: Option<RuntimeBindingId>,
    pinned: bool,
    stored_payer: Option<ProviderAccountId>,
    payer: ProviderAccountId,
}

impl ProviderSwitches {
    // A provider move may leave one native conversation to resume another.
    // Check the actual leg of this agent on each side of the switch.
    pub(super) async fn check_source_writer(
        &self,
        row: &AgentRow,
    ) -> Result<(), ProviderSwitchError> {
        if row.ancestry.is_empty()
            && let Some(source) = read_agent_leg(
                &self.pool,
                &*self.read_damaged_from_sequence,
                row.session_id,
                row.agent_id,
                row.binding.provider_name.clone(),
            )
            .await?
        {
            self.providers
                .lookup(&source.provider_name)?
                .require_leg_writer(row.session_id, &source, WriterRead::Current)
                .await?;
        }
        Ok(())
    }

    /// Resolves the payer before reading the destination catalog.
    pub(super) async fn switch_landing(
        &self,
        row: &AgentRow,
        to: &AgentProviderBinding,
    ) -> Result<SwitchLanding, ProviderSwitchError> {
        let (leg, payer) = self.landing(row, to).await.map_err(|error| {
            if self.providers.descriptor(&to.provider_name).is_err() {
                DriverError::from(ProviderAxisInvalid::provider_not_registered(
                    row.agent_id,
                    &to.provider_name,
                ))
                .into()
            } else {
                error
            }
        })?;
        if row.binding.provider_name != to.provider_name {
            self.check_source_writer(row).await?;
        }
        if row.ancestry.is_empty()
            && let Some(destination) = &leg
        {
            self.providers
                .lookup(&destination.provider_name)?
                .require_leg_writer(row.session_id, destination, WriterRead::Current)
                .await?;
        }
        Ok(SwitchLanding {
            pinned: leg
                .as_ref()
                .is_some_and(|leg| leg.spawn_config.is_account_pinned),
            conversation: leg
                .as_ref()
                .and_then(|binding| binding.resume_handle.as_deref())
                .map(conversation_key),
            stored_payer: leg
                .as_ref()
                .map(|leg| leg.spawn_config.provider_account_id.clone()),
            leg: leg.map(|binding| binding.id),
            payer,
        })
    }

    /// Read the mode again before applying the prior effort selected for that mode.
    pub(super) async fn read_mode(
        &self,
        session: SessionId,
    ) -> Result<SessionMode, ProviderSwitchError> {
        self.pool
            .read(ReadLength::Short, move |reader| {
                read_session_mode(reader, &session).map_err(ProviderSwitchError::from)
            })
            .await
    }

    /// Both acceptance and settlement address this agent's own catalog.
    pub(super) async fn check_landing(
        &self,
        row: &AgentRow,
        target: &AgentBindingSwitchTarget,
        landing: &SwitchLanding,
        toggle: Option<&EffortToggleSelection>,
    ) -> Result<CheckedBindingSwitch, DriverError> {
        if let Some(selection) = toggle {
            ProviderAxisInvalid::check_model_listed(
                row.agent_id,
                selection.model.as_str(),
                selection.scope.account == landing.payer
                    && selection.scope.conversation == landing.conversation,
            )?;
        }
        check_binding_switch(
            &self.providers,
            row.agent_id,
            ListModelsParams {
                session_id: Some(row.session_id),
                independent_agent: (!row.ancestry.is_empty()).then_some(row.agent_id),
                provider_account_id: Some(landing.payer.clone()),
            },
            &row.binding,
            target,
            toggle,
        )
        .await
    }

    /// Discard even a refusal if another binding or account took over during a locked read.
    pub(super) async fn verify_landing(
        &self,
        row: &AgentRow,
        to: &AgentProviderBinding,
        landing: &SwitchLanding,
    ) -> Result<(), ProviderSwitchError> {
        if self.current_landing(row, to).await? != *landing {
            return Err(PermissionCheck::expired().into());
        }
        Ok(())
    }

    async fn current_landing(
        &self,
        row: &AgentRow,
        to: &AgentProviderBinding,
    ) -> Result<SwitchLanding, ProviderSwitchError> {
        if self.read_row(row.agent_id).await?.binding != row.binding {
            return Err(PermissionCheck::expired().into());
        }
        self.switch_landing(row, to).await
    }

    /// Hold the payer through the write. On a first opening the pin or the current
    /// account must still apply. A returning conversation keeps its original history
    /// while the new payer is checked separately.
    pub(super) fn landing_guards(
        &self,
        row: &AgentRow,
        to: &AgentProviderBinding,
        landing: &SwitchLanding,
    ) -> Vec<WriteStatement> {
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &row.session_id, None);
        let mut guards = vec![runtime_payer_guard(
            &row.session_id,
            &SessionLead {
                agent_id: row.agent_id,
                binding: to.clone(),
            },
            bound,
            true,
            landing.leg.as_ref().zip(landing.stored_payer.as_ref()),
        )];
        if landing.stored_payer.as_ref() != Some(&landing.payer) {
            guards.push(if to.provider_account_id.is_some() {
                registered_account_guard(&landing.payer, &to.provider_name)
            } else {
                current_account_guard(&landing.payer, &to.provider_name)
            });
        }
        guards
    }

    /// Checks the pending switch, returning a brief only when the destination needs history.
    /// Storage failures leave the pending record intact.
    pub(crate) async fn settle(
        &self,
        agent_id: AgentId,
        switch_id: SwitchId,
        admitted: Option<&RunTarget>,
    ) -> Result<SwitchSettlement, ProviderSwitchError> {
        let _hold = self.locks.acquire(agent_id).await;
        let row = self.read_row(agent_id).await?;
        let Some(pending) = row
            .pending_switch
            .clone()
            .filter(|pending| pending.switch.switch_id == switch_id)
        else {
            return Ok(SwitchSettlement::Abandoned);
        };
        let target = &pending.switch.pending_axes;
        let mut to = target_binding(&row.binding, target, None);
        let admitted = admitted.filter(|admitted| {
            admitted.lead.binding.provider_name == to.provider_name
                && admitted.lead.binding.provider_account_id == to.provider_account_id
        });
        let mut landing = match self.switch_landing(&row, &to).await {
            Ok(landing) => landing,
            Err(ProviderSwitchError::Driver(error)) => {
                let Some((reason, account_state)) = failure_of(&error, target) else {
                    return Err(error.into());
                };
                if admitted.is_some() && account_state.is_some() {
                    return Err(error.into());
                }
                return self
                    .settle_failed(&row, &pending, reason, account_state)
                    .await;
            }
            Err(error) => return Err(error),
        };
        // Only a pin fixes the payer before a conversation opens.
        if landing.leg.is_none()
            && to.provider_account_id.is_some()
            && admitted.is_some_and(|start| start.account != landing.payer)
        {
            return Err(PermissionCheck::expired().into());
        }
        let toggle = pending.effort_toggle.as_ref();
        let answer = loop {
            let answer = self.check_landing(&row, target, &landing, toggle).await;
            let current = self.current_landing(&row, &to).await?;
            if current == landing {
                break answer;
            }
            // A payer change invalidates the catalog result, including a refusal.
            // Keep the pending selection only for the same unpinned conversation.
            if to.provider_account_id.is_some()
                || landing.leg != current.leg
                || landing.conversation != current.conversation
            {
                return Err(PermissionCheck::expired().into());
            }
            landing = current;
        };
        if let Some(selection) = toggle
            && (selection.source_model_id != row.binding.model_id
                || self.read_mode(row.session_id).await? != selection.mode)
        {
            return self
                .settle_failed(
                    &row,
                    &pending,
                    AgentBindingSwitchFailureReason::TargetUnstartable,
                    None,
                )
                .await;
        }
        let checked = match answer {
            Ok(checked) => checked,
            Err(error) => {
                let Some((reason, account_state)) = failure_of(&error, target) else {
                    return Err(error.into());
                };
                return self
                    .settle_failed(&row, &pending, reason, account_state)
                    .await;
            }
        };
        to.effort = checked.effort;
        let mut patch = if admitted.is_some() || target.output_speed.is_some() || toggle.is_some() {
            self.landing_guards(&row, &to, &landing)
        } else {
            Vec::new()
        };
        let SwitchLanding {
            leg,
            pinned,
            payer: landed_provider_account_id,
            stored_payer: _,
            conversation,
        } = landing;
        let changes_provider = row.binding.provider_name != to.provider_name;
        // A pin belongs to the destination's own conversation. Restore it before
        // composing the launch and the binding change that future follows will read.
        if changes_provider && pinned && row.ancestry.is_empty() {
            to.provider_account_id = Some(landed_provider_account_id.clone());
        }
        // The pending switch excludes new starts until this settlement or hand-over lands.
        if row.ancestry.is_empty()
            && (changes_provider || row.binding.provider_account_id != to.provider_account_id)
        {
            self.voice
                .finish_for(|session, _| session == row.session_id)
                .await?;
        }
        if changes_provider
            && let Some(previous) = read_agent_leg(
                &self.pool,
                &*self.read_damaged_from_sequence,
                row.session_id,
                agent_id,
                row.binding.provider_name.clone(),
            )
            .await?
        {
            let window = to
                .larger_window
                .or(checked.context_window)
                .map_or(0, SafeInt::get);
            let target = RunTarget {
                is_fresh: false,
                lead: SessionLead {
                    agent_id,
                    binding: to,
                },
                account: landed_provider_account_id,
            };
            return self
                .prepare_hand_over(row, pending, previous, target, window)
                .await;
        }
        patch.extend(
            target
                .output_speed
                .as_ref()
                .zip(leg.as_ref().filter(|_| !changes_provider))
                .map(|(output_speed, leg)| write_output_speed(leg, output_speed)),
        );
        let changed =
            SessionEvent::AgentProviderBindingChanged(AgentProviderBindingChangedPayload {
                scratch_lead: None,
                inherited_from_parent: None,
                switch_id: switch_id.clone(),
                source: AgentBindingChangeSource::Selection,
                declared_losses: Vec::new(),
                continuity: AgentBindingContinuity::InPlace,
                session_id: row.session_id,
                agent_id,
                actor: pending.actor.clone(),
                from: row.binding.clone(),
                to: to.clone(),
                landed_provider_account_id: landed_provider_account_id.clone(),
                previous_landed_provider_account_id: None,
                hand_over_brief_bytes: None,
            });
        if !self
            .commit_settlement(
                row.session_id,
                agent_id,
                &pending,
                &changed,
                patch,
                checked
                    .review_on_selection
                    .filter(|_| row.ancestry.is_empty())
                    .zip(leg)
                    .map(|(warning, leg)| ModelReview {
                        warning,
                        leg,
                        conversation,
                    }),
            )
            .await?
        {
            return Ok(SwitchSettlement::Abandoned);
        }
        Ok(SwitchSettlement::Settled {
            target: Some(Box::new(RunTarget {
                is_fresh: false,
                lead: SessionLead {
                    agent_id,
                    binding: to,
                },
                account: landed_provider_account_id,
            })),
            disposition: Box::new(AgentBindingSwitchDisposition::Applied {
                switch_id,
                continuity: InPlaceContinuity::Value,
                declared_losses: BoundedVec::new(Vec::new()).expect("no loss is an empty list"),
            }),
        })
    }

    /// A retained conversation on another provider can have missed a default change.
    /// Keep a live conversation on the payer the driver actually accepted.
    pub(super) async fn landing(
        &self,
        row: &AgentRow,
        to: &AgentProviderBinding,
    ) -> Result<(Option<RuntimeBinding>, ProviderAccountId), ProviderSwitchError> {
        let leg = read_agent_leg(
            &self.pool,
            &*self.read_damaged_from_sequence,
            row.session_id,
            row.agent_id,
            to.provider_name.clone(),
        )
        .await?;
        let account = match (&leg, &to.provider_account_id) {
            (Some(leg), None)
                if row.ancestry.is_empty() && row.binding.provider_name != to.provider_name =>
            {
                returning_payer(
                    &self.pool,
                    &*self.read_damaged_from_sequence,
                    row.session_id,
                    row.agent_id,
                    leg,
                )
                .await?
            }
            (Some(leg), _) => leg.spawn_config.provider_account_id.clone(),
            (None, Some(pinned)) => pinned.clone(),
            (None, None) => self
                .account_reader
                .current_account(to.provider_name.clone())
                .await
                .map_err(ProviderSwitchError::AccountRead)?
                .into_required()?,
        };
        Ok((leg, account))
    }

    /// Fails `pending`, the switch `row`'s agent has pending, for `reason`, with `account_state`
    /// exactly on `accountUnavailable`: `agent.providerBinding.changeFailed` keeps the binding and
    /// clears the switch; `Abandoned`, with nothing written, once the switch has left the row. It
    /// takes no lock of its own, since the compare-and-set is what keeps a newer switch.
    pub(crate) async fn settle_failed(
        &self,
        row: &AgentRow,
        pending: &StoredPendingSwitch,
        reason: AgentBindingSwitchFailureReason,
        account_state: Option<AgentBindingSwitchAccountState>,
    ) -> Result<SwitchSettlement, ProviderSwitchError> {
        let switch_id = pending.switch.switch_id.clone();
        let failed = SessionEvent::AgentProviderBindingChangeFailed(
            AgentProviderBindingChangeFailedPayload {
                switch_id: switch_id.clone(),
                reason,
                account_state,
                session_id: row.session_id,
                agent_id: row.agent_id,
                actor: pending.actor.clone(),
                from: row.binding.clone(),
                attempted: pending.switch.pending_axes.clone(),
            },
        );
        if !self
            .commit_settlement(row.session_id, row.agent_id, pending, &failed, None, None)
            .await?
        {
            return Ok(SwitchSettlement::Abandoned);
        }
        Ok(SwitchSettlement::Settled {
            target: None,
            disposition: Box::new(AgentBindingSwitchDisposition::Failed {
                switch_id,
                reason,
                account_state,
            }),
        })
    }

    // Appends `event` with, in its write, the compare-and-set that clears `switch_id` from
    // `agent_id`'s row, then `patch`, and keeps a committed move of the lead as the last pick;
    // answers false, with nothing written, when the switch has left the row.
    pub(super) async fn commit_settlement(
        &self,
        session_id: SessionId,
        agent_id: AgentId,
        pending: &StoredPendingSwitch,
        event: &SessionEvent,
        patch: impl IntoIterator<Item = WriteStatement>,
        review_on_selection: Option<ModelReview>,
    ) -> Result<bool, ProviderSwitchError> {
        let mut transactional_prelude =
            vec![clear_pending_switch(&agent_id, &pending.switch.switch_id)];
        transactional_prelude.extend(patch);
        let selected_model = matches!(event,
            SessionEvent::AgentProviderBindingChanged(changed)
                if selects_model(&changed.from, &pending.switch.pending_axes));
        if selected_model {
            transactional_prelude.push(replace_provider_model(&session_id, &agent_id));
        }
        let draft = SessionEventDraft::of_session(session_id, event)?;
        let linkage = SessionEventLinkage {
            transactional_prelude,
            ..SessionEventLinkage::default()
        };
        if let (Some(review), SessionEvent::AgentProviderBindingChanged(change)) =
            (review_on_selection, event)
        {
            match self
                .sessions
                .apply_model_selection(change, review, draft, linkage)
                .await
            {
                Ok(()) => {}
                Err(ProviderSessionError::LevelNotStored {
                    cause: NoticeWriteError::Emit(error),
                    ..
                }) if error.refused_statement_index() == Some(SWITCH_STANDS_INDEX) => {
                    return Ok(false);
                }
                Err(error) => return Err(ProviderSwitchError::Selection(Box::new(error))),
            }
        } else if let Err(error) = self.appender.append(draft, linkage).await {
            if error.refused_statement_index() == Some(SWITCH_STANDS_INDEX) {
                return Ok(false);
            }
            return Err(error.into());
        }
        self.keep_lead_move_as_last_pick(event, selected_model, pending)
            .await;
        Ok(true)
    }
}

// Why a re-check's refusal of `target` fails the switch, with the account's state exactly on an
// account failure; `None` for a driver error that refuses nothing of the target, which surfaces.
fn failure_of(
    error: &DriverError,
    target: &AgentBindingSwitchTarget,
) -> Option<(
    AgentBindingSwitchFailureReason,
    Option<AgentBindingSwitchAccountState>,
)> {
    match error {
        DriverError::ProviderAxisInvalid(invalid) => {
            let reason = match invalid.axis {
                ProviderAxis::ProviderName => AgentBindingSwitchFailureReason::ProviderUnavailable,
                ProviderAxis::ModelId | ProviderAxis::LargerWindow => {
                    AgentBindingSwitchFailureReason::ModelUnavailable
                }
                ProviderAxis::OutputSpeed => {
                    AgentBindingSwitchFailureReason::OutputSpeedUnavailable
                }
                ProviderAxis::Options => AgentBindingSwitchFailureReason::TargetUnstartable,
            };
            Some((reason, None))
        }
        // The check's one capability refusal is the speed's, asked only for a target naming one.
        DriverError::Refused(refusal)
            if refusal.code == RefusalCode::ProviderCapabilityUnsupported
                && target.output_speed.is_some() =>
        {
            Some((
                AgentBindingSwitchFailureReason::OutputSpeedUnavailable,
                None,
            ))
        }
        DriverError::Refused(refusal) if refusal.code.as_str().starts_with("provider.account.") => {
            Some((
                AgentBindingSwitchFailureReason::AccountUnavailable,
                Some(account_state_of(error)),
            ))
        }
        DriverError::Refused(_)
        | DriverError::Unanswered(_)
        | DriverError::SteerTurnEnded(_)
        | DriverError::RunRefused(_)
        | DriverError::CapabilityProbe(_)
        | DriverError::ExecutableUnresolvable(_)
        | DriverError::ModelCatalogUnreadable(_)
        | DriverError::RuleNotKept(_)
        | DriverError::SkillNotListed(_)
        | DriverError::NoPersonServerEntry(_)
        | DriverError::SignInFailed(_)
        | DriverError::SessionTurnInFlight { .. }
        | DriverError::Internal(_) => None,
    }
}

#[cfg(test)]
mod tests;
