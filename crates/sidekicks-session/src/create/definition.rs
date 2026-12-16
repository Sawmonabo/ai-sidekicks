//! A saved sidekick can lead a regular session or its single scratch chat.

use std::borrow::Cow;
use std::sync::LazyLock;

use serde_json::Value;
use sidekicks_agent::definition::run_start_resolution::{
    AgentResolutionError, AgentResolutionTarget, resolve_agent,
};
use sidekicks_contracts::agent::definition::AgentDefinitionId;
use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::session::directory::{
    SessionBinding, SessionCreateDefinitionRequest, SessionCreateResponse, SessionLead,
};
use sidekicks_contracts::session::methods::{SessionShape, SessionState};
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_provider::account::resolver::{current_account_guard, registered_account_guard};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};

use super::{CreateTarget, ResolvedAccount, SessionCreateError, SessionCreation};

static REUSE_SCRATCH: LazyLock<String> = LazyLock::new(|| {
    let closed = <&'static str>::from(SessionState::Closed);
    let purging = <&'static str>::from(SessionState::PurgeRequested);
    format!(
        "INSERT INTO scratch_session_keys (client_idempotency_key, session_id)
         SELECT ?1, session.id FROM sessions AS session
           JOIN session_create_requests AS request ON request.session_id = session.id
          WHERE session.scratch_for_definition_id = ?2
            AND session.state NOT IN ('{closed}', '{purging}')
            AND NOT EXISTS (SELECT 1 FROM session_create_requests WHERE client_idempotency_key = ?1)
         ON CONFLICT(client_idempotency_key) DO NOTHING"
    )
});

impl SessionCreation {
    /// Starts a saved lead, serializing scratch requests for this definition across windows.
    pub(super) async fn start_definition(
        &self,
        request: &SessionCreateDefinitionRequest,
    ) -> Result<SessionCreateResponse, SessionCreateError> {
        let definition_id = request.lead_definition_id;
        let scratch_for = request.scratch.map(|_| definition_id);
        // Different windows can press Try it under different request keys.
        let _held = match scratch_for {
            Some(id) => {
                let held = self.scratch_sessions.acquire(id).await;
                if let Some(result) = self
                    .reuse_scratch(id, &request.client_idempotency_key)
                    .await?
                {
                    return Ok(result);
                }
                Some(held)
            }
            None => None,
        };
        loop {
            let overrides = request.lead.as_ref().map(|lead| {
                let Value::Object(fields) =
                    serde_json::to_value(lead).expect("a session lead writes as JSON")
                else {
                    unreachable!("a lead is an object")
                };
                fields
            });
            let agent = resolve_agent(
                &self.reads,
                &self.providers,
                AgentResolutionTarget::Lead(definition_id),
                overrides,
            )
            .await
            .map_err(resolution_error)?;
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
                target.group_id = request.group_id;
            }
            match self.start_session(target, Some(agent), scratch_for).await {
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

    async fn reuse_scratch(
        &self,
        definition: AgentDefinitionId,
        key: &ClientUuid,
    ) -> Result<Option<SessionCreateResponse>, SessionCreateError> {
        // A close or purge that wins the write leaves this key free for a new scratch chat.
        // A repeated key always reads its own result, even if another chat has since opened.
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(REUSE_SCRATCH.as_str()),
                bindings: StatementBindings::Positional(vec![
                    key.as_str().to_owned().into(),
                    definition.to_string().into(),
                ]),
                expected_row_count: None,
            }])
            .await?;
        let Some(recorded) = self.read_recorded(key.clone()).await? else {
            return Ok(None);
        };
        self.answer_recorded(recorded).await.map(Some)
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
pub(super) fn session_lead(binding: &AgentProviderBinding) -> SessionLead {
    SessionLead {
        provider_name: binding.provider_name.clone(),
        model_id: binding.model_id.clone(),
        effort: binding.effort.clone(),
        output_speed: binding.output_speed.clone(),
        options: binding.options.clone(),
        larger_window: binding.larger_window,
    }
}
