//! A provider's initial model choice or session-wide reroute changes the lead's binding
//! in the same write as the conversation or the rerouted turn.

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::agent::definition::binding::{AgentProviderBinding, ProviderToken};
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingChangeSource, AgentBindingContinuity, AgentProviderBindingChangedPayload,
    mint_switch_id,
};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::event::usage::ModelRerouteScope;
use sidekicks_contracts::machine::settings::LastLeadModel;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_provider::driver::session_control::ResolvedModel;
use sidekicks_provider::runtime_binding::store::read_binding;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::appender::SessionEventDraft;
use sidekicks_store::events::session::read::session_read_bound;

use crate::run::agent::{RunAgentReader, SessionLead, lead_binding_guard, read_session_lead};
use crate::run::engine::RunEngine;
use crate::run::engine::errors::RunEngineError;
use crate::run::state_change::RunWriteCompanions;
use crate::run::stored_leg::{read_lead_binding_on, runtime_payer_guard};

impl RunEngine {
    /// Prepare the silent change before dispatch. A fork can replace the resume handle,
    /// but only the same lead and payer may commit the new model with the receipt.
    pub(crate) async fn retry_model_change(
        &self,
        session_id: SessionId,
        run_id: RunId,
        model_id: ProviderToken,
    ) -> Result<Option<Box<RunWriteCompanions>>, RunEngineError> {
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session_id, None);
        let device = self.machine_device_id.clone();
        self.pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let Some(current) =
                    read_lead_binding_on(&snapshot, &session_id, bound, None, false)?
                else {
                    return Ok(None);
                };
                let Some(leg) = current.binding.filter(|leg| leg.run_id == run_id) else {
                    return Ok(None);
                };
                let account = leg.spawn_config.provider_account_id;
                let statements = vec![
                    lead_binding_guard(&session_id, current.sequence, bound),
                    runtime_payer_guard(
                        &session_id,
                        &current.lead,
                        bound,
                        false,
                        Some((&leg.id, &account)),
                    ),
                ];
                let change = current.lead.provider_model_change(
                    session_id,
                    account,
                    device,
                    ResolvedModel {
                        model_id,
                        larger_window: None,
                    },
                );
                Ok(Some(Box::new(RunWriteCompanions {
                    statements,
                    preceding_events: vec![SessionEventDraft::of_session(session_id, &change)?],
                    ..RunWriteCompanions::default()
                })))
            })
            .await
    }

    /// The `agent.providerBinding.changed` that moves the session's lead onto the model of
    /// `event`, a reroute that arrived on the leg `leg_id`, landing on that leg's account; `None`
    /// for any other event, a reroute that holds for less than the session, one of a run or an
    /// agent other than the lead's, or one to the model the lead already runs. A failed read, a
    /// log with no lead or a leg with no row moves nothing and is logged, so the reroute itself
    /// is still written.
    pub(crate) async fn session_reroute_change(
        &self,
        leg_id: &RuntimeBindingId,
        event: &SessionEvent,
    ) -> Option<SessionEvent> {
        let SessionEvent::AgentTurnRerouted(reroute) = event else {
            return None;
        };
        if reroute.scope != ModelRerouteScope::Session {
            return None;
        }
        let (session_id, run_id, named_agent) =
            (reroute.session_id, reroute.run_id, reroute.agent_id);
        let leg_id = leg_id.clone();
        let read_damaged_from_sequence = Arc::clone(&self.read_damaged_from_sequence);
        let reading = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let read_bound =
                    session_read_bound(&*read_damaged_from_sequence, &session_id, None);
                let Some(lead) = read_session_lead(reader, &session_id, read_bound)? else {
                    return Ok::<_, RunEngineError>(LeadReroute::NoLead);
                };
                let run_agent = RunAgentReader::new(reader).read_agent(&session_id, &run_id)?;
                if named_agent.is_some_and(|agent_id| agent_id != lead.agent_id)
                    || run_agent != lead.agent_id
                {
                    return Ok(LeadReroute::NotTheLead);
                }
                Ok(match read_binding(reader, &leg_id)? {
                    Some(leg) => LeadReroute::Lead(lead, leg.spawn_config.provider_account_id),
                    None => LeadReroute::NoLeg,
                })
            })
            .await;
        let (lead, landed_provider_account_id) = match reading {
            Ok(LeadReroute::Lead(lead, account)) => (lead, account),
            Ok(LeadReroute::NotTheLead) => return None,
            Ok(LeadReroute::NoLead) => {
                tracing::warn!(
                    session_id = %session_id,
                    "a session-long reroute moved no lead: the session's log names none"
                );
                return None;
            }
            Ok(LeadReroute::NoLeg) => {
                tracing::warn!(
                    session_id = %session_id,
                    "a session-long reroute moved no lead: the leg it arrived on has no row"
                );
                return None;
            }
            Err(error) => {
                tracing::warn!(
                    session_id = %session_id,
                    error = &error as &(dyn Error + 'static),
                    "a session-long reroute moved no lead: the lead could not be read"
                );
                return None;
            }
        };
        if lead.binding.model_id == reroute.to_model {
            return None;
        }
        let resolved = ResolvedModel {
            model_id: reroute.to_model.clone(),
            larger_window: lead.binding.larger_window,
        };
        Some(lead.provider_model_change(
            session_id,
            landed_provider_account_id,
            self.machine_device_id.clone(),
            resolved,
        ))
    }
}

impl SessionLead {
    /// Record a provider's model decision without changing the user's other choices.
    /// Initial selection ends preview even when the provider confirms its model.
    pub fn provider_model_change(
        self,
        session_id: SessionId,
        landed_provider_account_id: ProviderAccountId,
        actor: DeviceId,
        resolved: ResolvedModel,
    ) -> SessionEvent {
        let selection = LastLeadModel {
            model_id: resolved.model_id,
            larger_window: resolved.larger_window,
            ..LastLeadModel::from(&self.binding)
        };
        self.provider_selection_change(session_id, landed_provider_account_id, actor, &selection)
    }

    /// Keep effort, model and window together when the provider selected all three.
    pub(super) fn provider_selection_change(
        self,
        session_id: SessionId,
        landed_provider_account_id: ProviderAccountId,
        actor: DeviceId,
        selection: &LastLeadModel,
    ) -> SessionEvent {
        let to = AgentProviderBinding {
            model_id: selection.model_id.clone(),
            effort: selection.effort.clone(),
            larger_window: selection.larger_window,
            ..self.binding.clone()
        };
        SessionEvent::AgentProviderBindingChanged(AgentProviderBindingChangedPayload {
            scratch_lead: None,
            inherited_from_parent: None,
            switch_id: mint_switch_id(),
            source: AgentBindingChangeSource::ModelReroute,
            declared_losses: Vec::new(),
            continuity: AgentBindingContinuity::InPlace,
            session_id,
            agent_id: self.agent_id,
            actor,
            from: self.binding,
            to,
            landed_provider_account_id,
            previous_landed_provider_account_id: None,
            hand_over_brief_bytes: None,
        })
    }
}

// What the read for a session-long reroute found of the session's lead.
enum LeadReroute {
    // The reroute is the lead's: its binding as the log leaves it, and the account of the leg the
    // reroute arrived on.
    Lead(SessionLead, ProviderAccountId),
    NotTheLead,
    NoLead,
    NoLeg,
}
