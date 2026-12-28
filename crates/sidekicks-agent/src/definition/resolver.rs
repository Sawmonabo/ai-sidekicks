//! Select one provider binding and check it against the account registry and the driver's catalog.

use sidekicks_contracts::agent::definition::binding::{
    AgentBindingOverrides, AgentListedBindings, AgentListedProviderBinding, AgentProviderBinding,
    INHERIT_MODEL, ProviderToken, SupportedListedBinding,
};
use sidekicks_contracts::agent::definition::{AgentDefinitionId, AgentId};
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::workflow::definition::item::WorkflowStepAgentResolutionRefusedDetails;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::resolver::select_current_account;
use sidekicks_provider::driver::capabilities::{DriverCapabilityFlag, model_for_binding};
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    LeadBindingCheckParams, ListModelsParams,
};
use sidekicks_provider::driver::default_model::read_default_model;
use sidekicks_provider::driver::error_causes::ProviderAxisInvalid;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_control::SessionAccountPin;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

use super::run_start_resolution::AgentResolutionError;
use super::store::StoredDefinition;
use crate::errors::AgentDefinitionRefusal;

/// Resolves exactly the binding the caller selected. Refuses an unknown provider, account or
/// model and propagates read failures. The provider decides the effort it can apply.
pub(super) async fn resolve_binding(
    pool: &DatabaseReadPool,
    providers: &ProviderRegistry,
    agent_id: AgentId,
    definition: Option<&StoredDefinition>,
    request: AgentBindingOverrides,
) -> Result<(AgentProviderBinding, SessionAccountPin), AgentResolutionError> {
    let definition_id = definition.map(|stored| stored.definition_id);
    let (provider_name, saved) = select_binding(definition, request.provider_name)?;
    let Ok(driver) = providers.lookup(&provider_name) else {
        return Err(AgentResolutionError::Refused(
            WorkflowStepAgentResolutionRefusedDetails::ProviderUnsupported {
                definition_id,
                unsupported_provider_name: ProviderToken::new(provider_name.to_string())
                    .expect("a provider id fits a provider token"),
            },
        ));
    };
    let native = definition.and_then(|row| row.fields.native_for(&provider_name));
    let requested_model = request.model_id.or_else(|| {
        saved
            .filter(|binding| native.is_none() || binding.model_id.as_str() != INHERIT_MODEL)
            .map(|binding| binding.model_id.clone())
    });
    if definition_id.is_some() && requested_model.is_none() && saved.is_none() {
        return Err(AgentResolutionError::Refused(
            WorkflowStepAgentResolutionRefusedDetails::ModelUnavailable {
                definition_id,
                provider_name,
                model_id: None,
            },
        ));
    }
    let pin = request
        .provider_account_id
        .unwrap_or_else(|| saved.and_then(|row| row.provider_account_id.clone()));
    let account_pin = if pin.is_some() {
        SessionAccountPin::Pinned
    } else {
        SessionAccountPin::FollowsCurrent
    };
    let (account, models) = read_catalog(
        pool,
        driver.as_ref(),
        definition_id,
        &provider_name,
        pin,
        None,
    )
    .await?;
    let (model_id, default_window) = match requested_model {
        Some(model) => (model, None),
        None => {
            let row = read_default_model(&provider_name, &models)?;
            (
                row.native_id().clone(),
                if row.larger_window {
                    row.context_window
                } else {
                    None
                },
            )
        }
    };
    let larger_window = request
        .larger_window
        .unwrap_or_else(|| saved.and_then(|row| row.larger_window).or(default_window));
    let model_id = check_model(
        providers,
        &models,
        SelectedModel {
            agent_id,
            definition_id,
            provider_name: &provider_name,
            model_id: &model_id,
            larger: larger_window.is_some(),
            speed: request.output_speed.as_ref().and_then(Option::as_ref),
        },
    )?;
    let options = request.options.flatten();
    if options.is_some() {
        driver.check_lead_binding(LeadBindingCheckParams {
            agent_id,
            options: options.clone(),
        })?;
    }
    let binding = AgentProviderBinding {
        provider_name,
        provider_account_id: Some(account),
        model_id,
        effort: request
            .effort
            .unwrap_or_else(|| saved.and_then(|row| row.effort.clone())),
        output_speed: request.output_speed.flatten(),
        options,
        larger_window,
    };
    Ok((binding, account_pin))
}

/// Discovery and explicit selection use the same configured providers, default first.
pub(super) fn configured_bindings(
    bindings: &AgentListedBindings,
) -> impl Iterator<Item = &SupportedListedBinding> {
    std::iter::once(&bindings.default)
        .chain(&bindings.overrides)
        .filter_map(|binding| match binding {
            AgentListedProviderBinding::Supported(row) => Some(row),
            AgentListedProviderBinding::Unsupported(_) => None,
        })
}

/// Check the actual target before exposing any of the saved configuration.
pub(super) fn select_binding(
    definition: Option<&StoredDefinition>,
    requested: Option<ProviderToken>,
) -> Result<(ProviderId, Option<&SupportedListedBinding>), AgentResolutionError> {
    let definition_id = definition.map(|stored| stored.definition_id);
    let bindings = definition.map(|stored| &stored.fields.bindings);
    let (provider, binding) = if let Some(name) = requested {
        let Some(provider) = ProviderId::new(name.as_str().to_owned()) else {
            return Err(AgentResolutionError::Refused(
                WorkflowStepAgentResolutionRefusedDetails::ProviderUnsupported {
                    definition_id,
                    unsupported_provider_name: name,
                },
            ));
        };
        let binding = bindings.and_then(|bindings| {
            configured_bindings(bindings).find(|row| row.provider_name == provider)
        });
        (provider, binding)
    } else {
        match &bindings
            .ok_or(AgentResolutionError::MissingProvider)?
            .default
        {
            AgentListedProviderBinding::Supported(row) => (row.provider_name.clone(), Some(row)),
            AgentListedProviderBinding::Unsupported(row) => {
                return Err(AgentResolutionError::Refused(
                    WorkflowStepAgentResolutionRefusedDetails::ProviderUnsupported {
                        definition_id,
                        unsupported_provider_name: row.unsupported_provider_name.clone(),
                    },
                ));
            }
        }
    };
    if definition.is_some_and(|row| row.load_failed_on(&provider)) {
        return Err(AgentDefinitionRefusal::Unreadable.into());
    }
    Ok((provider, binding))
}

struct SelectedModel<'a> {
    agent_id: AgentId,
    definition_id: Option<AgentDefinitionId>,
    provider_name: &'a ProviderId,
    model_id: &'a ProviderToken,
    larger: bool,
    speed: Option<&'a ProviderToken>,
}

fn check_model(
    providers: &ProviderRegistry,
    models: &[ProviderModel],
    selected: SelectedModel<'_>,
) -> Result<ProviderToken, AgentResolutionError> {
    let SelectedModel {
        agent_id,
        definition_id,
        provider_name,
        model_id,
        larger,
        speed,
    } = selected;
    // A new agent must explicitly select a known larger window. A model with
    // its own larger ID but no reported token count can only be selected by ID.
    let Some(model) = model_for_binding(models, model_id.as_str(), larger)
        .filter(|row| !row.larger_window || larger || row.context_window.is_none())
    else {
        return Err(AgentResolutionError::Refused(
            WorkflowStepAgentResolutionRefusedDetails::ModelUnavailable {
                definition_id,
                provider_name: provider_name.clone(),
                model_id: Some(model_id.clone()),
            },
        ));
    };
    let model_id = model.native_id().clone();
    // Only a run can choose speed or session options. Check those choices against
    // the same provider and model as the rest of this binding.
    if let Some(speed) = speed {
        providers
            .check_capability(provider_name, DriverCapabilityFlag::OutputSpeed)
            .map_err(DriverError::from)?;
        let descriptor = providers
            .descriptor(provider_name)
            .map_err(DriverError::from)?;
        ProviderAxisInvalid::check_output_speed(
            agent_id,
            speed.as_str(),
            models,
            model_id.as_str(),
            larger,
            descriptor.standard_output_speed,
        )
        .map_err(DriverError::from)?;
    }
    Ok(model_id)
}

/// Recheck the already selected model and speed on the actual conversation at dispatch.
/// A changed payer cannot silently substitute its default model.
pub async fn check_dispatch_model(
    pool: &DatabaseReadPool,
    providers: &ProviderRegistry,
    session_id: SessionId,
    agent: &AgentSubscribeEntry,
    account: &ProviderAccountId,
) -> Result<(), AgentResolutionError> {
    let binding = &agent.binding;
    let definition_id = agent
        .resolved_configuration
        .as_ref()
        .and_then(|saved| saved.resolved_from_definition_id);
    let driver = providers
        .lookup(&binding.provider_name)
        .map_err(DriverError::from)?;
    let (_, models) = read_catalog(
        pool,
        driver.as_ref(),
        definition_id,
        &binding.provider_name,
        Some(account.clone()),
        Some((session_id, agent.agent_id)),
    )
    .await?;
    check_model(
        providers,
        &models,
        SelectedModel {
            agent_id: agent.agent_id,
            definition_id,
            provider_name: &binding.provider_name,
            model_id: &binding.model_id,
            larger: binding.larger_window.is_some(),
            speed: binding.output_speed.as_ref(),
        },
    )?;
    Ok(())
}

// A failed catalog read belongs to its original login too. Never publish its failure
// or model choice after the selected account or credential has been replaced.
async fn read_catalog(
    pool: &DatabaseReadPool,
    driver: &dyn ProviderDriver,
    definition_id: Option<AgentDefinitionId>,
    provider: &ProviderId,
    pin: Option<ProviderAccountId>,
    conversation: Option<(SessionId, AgentId)>,
) -> Result<(ProviderAccountId, Vec<ProviderModel>), AgentResolutionError> {
    let resolve = || resolve_account(pool, definition_id, provider.clone(), pin.clone());
    let mut before = resolve().await?;
    loop {
        let models = driver
            .list_models(ListModelsParams {
                independent_agent: conversation.map(|(_, agent)| agent),
                session_id: conversation.map(|(session, _)| session),
                provider_account_id: Some(before.account_id.clone()),
            })
            .await;
        let after = resolve().await?;
        if before.same_payer_as(&after) {
            return Ok((before.account_id, models?));
        }
        before = after;
    }
}

// The model catalog needs a concrete account even when the conversation follows the default.
async fn resolve_account(
    pool: &DatabaseReadPool,
    definition_id: Option<AgentDefinitionId>,
    provider: ProviderId,
    pin: Option<ProviderAccountId>,
) -> Result<RegisteredAccount, AgentResolutionError> {
    pool.read(ReadLength::Short, move |reader| {
        let snapshot = reader.unchecked_transaction()?;
        let account = match pin {
            Some(account) => account,
            None => select_current_account(&snapshot, &provider)?.into_required()?,
        };
        if let Some(row) =
            query_registered_account(&snapshot, &account)?.filter(|row| row.provider == provider)
        {
            Ok(row)
        } else {
            Err(AgentResolutionError::Refused(
                WorkflowStepAgentResolutionRefusedDetails::AccountUnavailable {
                    definition_id,
                    provider_account_id: account,
                },
            ))
        }
    })
    .await
}
