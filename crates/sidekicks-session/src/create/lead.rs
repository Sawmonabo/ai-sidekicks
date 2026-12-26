//! Resolving the lead, account and provider settings for a new session.

use std::path::PathBuf;
use std::sync::Arc;

use rusqlite::Connection;
use serde_json::json;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::{MachineSettings, ProviderRowValues};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::directory::SessionLead;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::resolver::{current_account_guard, select_current_account};
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    LeadBindingCheckParams, LeadReadParams, LeadReading, ListModelsParams,
};
use sidekicks_provider::driver::error_causes::ProviderAxisInvalid;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{CreateTarget, NewSession, ResolvedAccount, SessionCreateError, SessionCreation};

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

    /// Validate a new draft's explicit speed against its chosen account before writing the lead.
    /// Fails if the capability, model or choice cannot be confirmed.
    pub(super) async fn check_initial_speed(
        &self,
        agent: &AgentSubscribeEntry,
        account: &ResolvedAccount,
    ) -> Result<(), SessionCreateError> {
        let binding = &agent.binding;
        let Some(speed) = &binding.output_speed else {
            return Ok(());
        };
        let provider = &binding.provider_name;
        self.providers
            .check_capability(provider, DriverCapabilityFlag::OutputSpeed)?;
        let standard = self.providers.descriptor(provider)?.standard_output_speed;
        if speed.as_str() == standard {
            return Ok(());
        }
        let rows = self
            .providers
            .lookup(provider)?
            .list_models(ListModelsParams {
                independent_agent: None,
                session_id: None,
                provider_account_id: Some(account.provider_account_id.clone()),
            })
            .await?;
        ProviderAxisInvalid::check_output_speed(
            agent.agent_id,
            speed.as_str(),
            &rows,
            binding.model_id.as_str(),
            binding.larger_window.is_some(),
            standard,
        )
        .map_err(DriverError::from)?;
        Ok(())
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

    /// Read the destination model and controls in this folder, preserving inherited
    /// choices and leaving reported effort out of the binding. Fails when the
    /// provider is disabled or its settings cannot be read.
    pub(super) async fn read_initial_lead(
        &self,
        payer: &RegisteredAccount,
        place: Option<Place>,
        folder: PathBuf,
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
                working_folder: Some(folder),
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

/// Read the current payer and its credential revision in the same snapshot.
/// Fails when the provider has no registered current account.
pub(super) fn current_lead_account(
    reader: &Connection,
    provider: &ProviderId,
) -> Result<RegisteredAccount, SessionCreateError> {
    let id = select_current_account(reader, provider)?.into_required()?;
    query_registered_account(reader, &id)?
        .filter(|account| account.provider == *provider)
        .ok_or_else(|| {
            DomainError::new(
                "The provider account is not registered",
                RefusalCode::ProviderAccountNotRegistered,
            )
            .into()
        })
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
        binding: AgentProviderBinding {
            provider_name: lead.provider_name.clone(),
            model_id: lead.model_id.clone(),
            provider_account_id: None,
            effort: lead.effort.clone(),
            output_speed: lead.output_speed.clone(),
            options: lead.options.clone(),
            larger_window: lead.larger_window,
        },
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
