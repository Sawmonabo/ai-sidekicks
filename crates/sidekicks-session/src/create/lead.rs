//! Resolving the lead, account and provider settings for a new session.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::{AgentProviderBinding, ProviderToken};
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::{MachineSettings, ProviderRowValues};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::directory::SessionLead;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::account::resolver::{
    active_credential_guard, check_sign_in, current_account_guard, current_catalog_account,
    read_current_models, registered_provider_account, select_current_account,
};
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    LeadBindingCheckParams, LeadReadParams, LeadReading, ListModelsParams,
};
use sidekicks_provider::driver::error_causes::ProviderAxisInvalid;
use sidekicks_provider::driver::session_control::check_effort_toggle;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_workspace::project::records::read_project_root_on;

use super::{
    CreateTarget, NewSession, ResolvedAccount, SessionCreateError, SessionCreation,
    project_folder_not_attached,
};

/// The model controls a session can request for another session.
pub struct SessionModelChoice {
    /// The exact provider token, including aliases absent from a model list.
    pub model: Option<ProviderToken>,
    /// An explicit effort replaces the inherited choice even without a model.
    pub effort: Option<ProviderToken>,
}

impl SessionModelChoice {
    /// Keep the original model's controls only while it is still the selected model.
    pub fn apply(self, lead: &mut SessionLead) {
        if let Some(model) = self.model
            && model != lead.model_id
        {
            lead.model_id = model;
            lead.output_speed = None;
            lead.options = None;
            lead.larger_window = None;
        }
        if self.effort.is_some() {
            lead.effort = self.effort;
        }
    }
}

impl SessionCreation {
    /// Resolves the lead, account and advisor before the session has a name or place.
    pub(super) async fn prepare_birth<'request>(
        &self,
        target: CreateTarget<'request>,
        session_id: SessionId,
        resolved: Option<AgentSubscribeEntry>,
    ) -> Result<(NewSession<'request>, ResolvedAccount), SessionCreateError> {
        let lead = target.lead;
        let agent_id = resolved.as_ref().map_or_else(
            || AgentId::try_from(mint_uuid_v7()).expect("a minted UUID is an agent id"),
            |agent| agent.agent_id,
        );
        let driver = self.lead_driver(agent_id, &lead.provider_name)?;
        let app_values = self.check_lead(agent_id, lead, driver.as_ref()).await?;
        let agent = match resolved {
            Some(agent) => agent,
            None => default_lead(
                agent_id,
                self.providers.descriptor(&lead.provider_name)?.name,
                lead,
            ),
        };
        let account = self.lead_account(&agent).await?;
        let advisor_pick = driver.session_advisor_pick(&app_values);
        let new_session = NewSession {
            session_id,
            target,
            repair: None,
            agent,
            scratch_for: None,
            place: None,
            advisor_pick,
            name: None,
        };
        Ok((new_session, account))
    }

    /// Validate a draft's speed and session effort command on the account about to run it.
    /// Fails if the capability, model or choice cannot be confirmed.
    pub(super) async fn check_initial_choices(
        &self,
        session: &NewSession<'_>,
        account: &ResolvedAccount,
    ) -> Result<Option<WriteStatement>, SessionCreateError> {
        let agent = &session.agent;
        if session.repair.is_some() || agent.resolved_configuration.is_some() {
            return Ok(None);
        }
        let binding = &agent.binding;
        let provider = &binding.provider_name;
        if binding.output_speed.is_some() {
            self.providers
                .check_capability(provider, DriverCapabilityFlag::OutputSpeed)?;
        }
        let standard = self.providers.descriptor(provider)?.standard_output_speed;
        let speed = binding
            .output_speed
            .as_ref()
            .filter(|speed| speed.as_str() != standard);
        let toggle = session.target.effort_toggle;
        if speed.is_none() && toggle.is_none() {
            return Ok(None);
        }
        if let Some(choice) = toggle {
            ProviderAxisInvalid::check_model_listed(
                agent.agent_id,
                binding.model_id.as_str(),
                choice.scope.account == account.provider_account_id
                    && choice.scope.conversation.is_none()
                    && session
                        .target
                        .session_mode
                        .is_none_or(|mode| mode == choice.mode),
            )
            .map_err(DriverError::from)?;
        }
        let id = account.provider_account_id.clone();
        let name = provider.clone();
        let generation = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let payer = registered_provider_account(reader, &name, &id)?;
                check_sign_in(
                    payer.health.as_ref().map(|health| health.state),
                    "Sign in again to check the model settings.",
                )?;
                Ok::<_, SessionCreateError>(payer.credential_generation)
            })
            .await?;
        let rows = self
            .providers
            .lookup(provider)?
            .list_models(ListModelsParams {
                independent_agent: None,
                session_id: None,
                provider_account_id: Some(account.provider_account_id.clone()),
            })
            .await?;
        if let Some(toggle) = toggle {
            check_effort_toggle(
                agent.agent_id,
                toggle,
                &rows,
                &binding.model_id,
                binding.larger_window.is_some(),
                binding.effort.as_ref(),
            )
            .map_err(DriverError::from)?;
        }
        if let Some(speed) = speed {
            ProviderAxisInvalid::check_output_speed(
                agent.agent_id,
                speed.as_str(),
                &rows,
                binding.model_id.as_str(),
                binding.larger_window.is_some(),
                standard,
            )
            .map_err(DriverError::from)?;
        }
        Ok(Some(active_credential_guard(
            &account.provider_account_id,
            generation,
        )))
    }

    /// Resolves the lead's provider, reporting a missing driver on its provider axis.
    pub(super) fn lead_driver(
        &self,
        agent_id: AgentId,
        provider: &ProviderId,
    ) -> Result<Arc<dyn ProviderDriver>, SessionCreateError> {
        // The registry's one refusal is a provider no driver answers.
        let Ok(driver) = self.providers.lookup(provider) else {
            return Err(
                DriverError::from(ProviderAxisInvalid::provider_not_registered(
                    agent_id, provider,
                ))
                .into(),
            );
        };
        Ok(driver)
    }

    /// Resolves the current account and the statement guarding it against a concurrent change.
    pub(super) async fn resolve_account(
        &self,
        provider: &ProviderId,
    ) -> Result<ResolvedAccount, SessionCreateError> {
        let provider = provider.clone();
        self.reads
            .read(
                ReadLength::Short,
                move |connection| -> Result<_, SessionCreateError> {
                    let provider_account_id =
                        select_current_account(connection, &provider)?.into_required()?;
                    Ok(ResolvedAccount {
                        guard: current_account_guard(&provider_account_id, &provider),
                        provider_account_id,
                    })
                },
            )
            .await
    }

    /// Check the new-session switch before looking up any destination models.
    pub(super) async fn enabled_settings(
        &self,
        provider: &ProviderId,
    ) -> Result<MachineSettings, SessionCreateError> {
        let settings = self
            .settings
            .read_machine_settings()
            .await
            .map_err(SessionCreateError::Settings)?;
        if !settings
            .provider_knobs
            .knobs_of(provider)
            .is_available_for_new_sessions()
        {
            return Err(provider_turned_off(provider).into());
        }
        Ok(settings)
    }

    /// Checks a new lead before committing a create or a hand-off.
    pub(super) async fn check_lead(
        &self,
        agent_id: AgentId,
        lead: &SessionLead,
        driver: &dyn ProviderDriver,
    ) -> Result<ProviderRowValues, SessionCreateError> {
        let settings = self.enabled_settings(&lead.provider_name).await?;
        driver.check_lead_binding(LeadBindingCheckParams {
            agent_id,
            options: lead.options.clone(),
        })?;
        let app_values = settings
            .provider_settings
            .as_map()
            .get(&lead.provider_name)
            .cloned()
            .unwrap_or_else(ProviderRowValues::default);
        Ok(app_values)
    }

    /// List models for an ordinary new session. Fails if disabled or the current
    /// account or its catalog cannot be confirmed.
    pub async fn draft_models(
        &self,
        provider: &ProviderId,
    ) -> Result<Vec<ProviderModel>, SessionCreateError> {
        self.enabled_settings(provider).await?;
        let driver = self.providers.lookup(provider)?;
        Ok(read_current_models(&self.reads, provider, driver.as_ref()).await?)
    }

    /// Preview a new session with no selected model. The provider chooses again
    /// in the final workspace. Fails if the project, login or settings are unavailable.
    pub async fn preview_initial_lead(
        &self,
        provider: &ProviderId,
        project: Option<ProjectId>,
        level: PermissionLevel,
    ) -> Result<SessionLead, SessionCreateError> {
        let payer = current_catalog_account(&self.reads, provider).await?;
        let (place, folder) = if let Some(project) = project {
            let root = self
                .reads
                .read(ReadLength::Short, move |reader| {
                    read_project_root_on(reader, &project)?.ok_or_else(|| {
                        SessionCreateError::from(project_folder_not_attached(project))
                    })
                })
                .await?;
            (root.place, Some(root.canonical_root))
        } else {
            (self.chat_place(provider).await?, None)
        };
        let (mut lead, _) = self
            .read_initial_lead(&payer, place, folder, None, Some(level))
            .await?;
        payer.verify_catalog_account(&self.reads).await?;
        // A preview is never a request for the provider's larger window.
        lead.larger_window = None;
        Ok(lead)
    }

    /// Read the destination model and controls in this folder, preserving inherited
    /// choices and leaving reported effort out of the binding. Fails when the
    /// provider is disabled or its settings cannot be read.
    pub(super) async fn read_initial_lead(
        &self,
        payer: &RegisteredAccount,
        place: Option<Place>,
        folder: Option<PathBuf>,
        inherited: Option<SessionLead>,
        requested_level: Option<PermissionLevel>,
    ) -> Result<(SessionLead, LeadReading), SessionCreateError> {
        let settings = self.enabled_settings(&payer.provider).await?;
        let knobs = settings.provider_knobs.knobs_of(&payer.provider);
        let reading = self
            .providers
            .lookup(&payer.provider)?
            .read_lead(LeadReadParams {
                requested_level,
                place,
                provider_account_id: payer.account_id.clone(),
                working_folder: folder,
                model_id: inherited.as_ref().map(|lead| lead.model_id.clone()),
                larger_window: inherited.as_ref().and_then(|lead| lead.larger_window),
                auto_compact_percent: knobs.auto_compact_percent,
            })
            .await?;
        let lead = inherited.unwrap_or_else(|| SessionLead {
            provider_name: payer.provider.clone(),
            model_id: reading.response.model_id.clone(),
            effort: None,
            output_speed: None,
            options: None,
            larger_window: reading.response.larger_window,
        });
        Ok((lead, reading))
    }
}

// Apply the chosen model settings with the account selection for this session.
pub(super) fn agent_binding(
    lead: &SessionLead,
    provider_account_id: Option<ProviderAccountId>,
) -> AgentProviderBinding {
    AgentProviderBinding {
        provider_name: lead.provider_name.clone(),
        model_id: lead.model_id.clone(),
        provider_account_id,
        effort: lead.effort.clone(),
        output_speed: lead.output_speed.clone(),
        options: lead.options.clone(),
        larger_window: lead.larger_window,
    }
}

/// The provider's own lead, following its current account.
pub(super) fn default_lead(
    agent_id: AgentId,
    name: &str,
    lead: &SessionLead,
) -> AgentSubscribeEntry {
    AgentSubscribeEntry {
        agent_id,
        name: FreeFormText::new(name.to_owned()).expect("a provider's name is short visible text"),
        binding: agent_binding(lead, None),
        observed_effort: None,
        observed_output_speed: None,
        observed_options: None,
        pending_switch: None,
        resolved_configuration: None,
        ancestry: Vec::new(),
        created_at: WireInstant::now(),
    }
}

// `provider.unavailable` for a lead whose provider is turned off for new sessions.
fn provider_turned_off(provider: &ProviderId) -> DomainError {
    DomainError::new(
        "The provider is turned off for new sessions.",
        RefusalCode::ProviderUnavailable,
    )
    .with_detail(json!({ "providerId": provider }))
}
