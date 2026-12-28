//! A saved sidekick can lead a regular session or its single scratch chat.

use sidekicks_agent::definition::run_start_resolution::{
    AgentResolutionError, AgentResolutionTarget, resolve_agent,
};
use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::session::directory::{
    SessionBinding, SessionCreateDefinitionRequest, SessionCreateResponse, SessionLead,
};
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_provider::account::resolver::{current_account_guard, registered_account_guard};

use super::scratch::CreationClient;
use super::{CreateTarget, ResolvedAccount, SessionCreateError, SessionCreation};

impl SessionCreation {
    /// Starts a saved lead, serializing scratch requests for this definition across windows.
    pub(super) async fn start_definition(
        &self,
        request: &SessionCreateDefinitionRequest,
        client: Option<&CreationClient>,
    ) -> Result<SessionCreateResponse, SessionCreateError> {
        let definition_id = request.lead_definition_id;
        let scratch_for = request.scratch.map(|_| definition_id);
        // Different windows can press Try it under different request keys.
        let _held = match scratch_for {
            Some(id) => Some(self.scratch_sessions.acquire(id).await),
            None => None,
        };
        let scratch = if let Some(id) = scratch_for {
            self.open_scratch(id).await?
        } else {
            None
        };
        let choices = scratch.as_ref().map_or_else(
            || request.lead.clone(),
            |chat| chat.choices(request.lead.clone()),
        );
        loop {
            let agent = resolve_agent(
                &self.reads,
                &self.providers,
                AgentResolutionTarget::Lead(definition_id),
                choices.clone(),
            )
            .await
            .map_err(resolution_error)?;
            if let Some(chat) = scratch {
                return self.reuse_scratch(request, client, chat, agent).await;
            }
            let lead = session_lead(&agent.agent.binding);
            let mut target = CreateTarget::chat(
                &request.client_idempotency_key,
                &lead,
                request.permission_level,
                request.session_mode,
            );
            if let SessionBinding::Project(project) = &request.binding {
                target.shape = SessionShape::Project;
                target.project_id = Some(project.project_id);
                target.execution_mode = project.execution_mode;
                target.request_head = project.request_head.as_deref();
                target.group_id = request.group_id;
            }
            match self
                .start_session(
                    target,
                    Some(agent),
                    scratch_for,
                    client.map(|caller| caller.keep_pick.as_ref()),
                )
                .await
            {
                // The model list and inherited defaults belong to the account just replaced.
                Err(SessionCreateError::LeadAccountChanged) => {}
                result => return result,
            }
        }
    }

    /// A lead's live account is its explicit pin. Its snapshot names the account whose catalog
    /// supplied its model, which must still be current when an unpinned lead is created.
    pub(super) async fn lead_account(
        &self,
        agent: &AgentSubscribeEntry,
    ) -> Result<ResolvedAccount, SessionCreateError> {
        let provider = &agent.binding.provider_name;
        if let Some(id) = &agent.binding.provider_account_id {
            return Ok(ResolvedAccount {
                provider_account_id: id.clone(),
                guard: registered_account_guard(id, provider),
            });
        }
        if let Some(id) = agent
            .resolved_configuration
            .as_ref()
            .and_then(|saved| saved.resolved_binding.provider_account_id.as_ref())
        {
            return Ok(ResolvedAccount {
                provider_account_id: id.clone(),
                guard: current_account_guard(id, provider),
            });
        }
        self.resolve_account(provider).await
    }
}

fn resolution_error(error: AgentResolutionError) -> SessionCreateError {
    if let AgentResolutionError::Provider(error) = error {
        SessionCreateError::Driver(error)
    } else {
        SessionCreateError::Refused(error.into_refusal())
    }
}

/// Copies the provider choices of a resolved binding, keeping account selection separate.
pub fn session_lead(binding: &AgentProviderBinding) -> SessionLead {
    SessionLead {
        provider_name: binding.provider_name.clone(),
        model_id: binding.model_id.clone(),
        effort: binding.effort.clone(),
        output_speed: binding.output_speed.clone(),
        options: binding.options.clone(),
        larger_window: binding.larger_window,
    }
}
