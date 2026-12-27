//! Select one provider binding and check it against the account registry and the driver's catalog.

use sidekicks_contracts::agent::definition::binding::{
    AgentBindingOverrides, AgentListedProviderBinding, AgentProviderBinding, INHERIT_MODEL,
    ProviderToken, SupportedListedBinding,
};
use sidekicks_contracts::agent::definition::{AgentDefinitionId, AgentId};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::find_provider_model_row;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::workflow::definition::item::WorkflowStepAgentResolutionRefusedDetails;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::resolver::select_current_account;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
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
use super::store::{DefinitionOrigin, StoredDefinition};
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
    let provider_file = definition.is_some_and(|row| match &row.place.origin {
        DefinitionOrigin::Provider(origin) => origin == &provider_name,
        DefinitionOrigin::Plugin(_) => true,
        DefinitionOrigin::Ours => false,
    });
    let requested_model = request.model_id.or_else(|| {
        saved
            .filter(|binding| !provider_file || binding.model_id.as_str() != INHERIT_MODEL)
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
    let account = resolve_account(pool, definition_id, provider_name.clone(), pin).await?;
    // A step can run under a different provider or in a different folder from the session lead.
    let models = driver
        .list_models(ListModelsParams {
            independent_agent: None,
            session_id: None,
            provider_account_id: Some(account.clone()),
        })
        .await?;
    let (model_id, default_window) = match requested_model {
        Some(model) => (model, None),
        None => {
            let row = read_default_model(&provider_name, &models)?;
            (
                row.id.clone(),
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
    // Some providers give a larger window its own model id and publish no token count.
    let row = find_provider_model_row(&models, model_id.as_str(), larger_window.is_some()).or_else(
        || {
            find_provider_model_row(&models, model_id.as_str(), true)
                .filter(|row| row.context_window.is_none())
        },
    );
    if row.is_none() {
        return Err(AgentResolutionError::Refused(
            WorkflowStepAgentResolutionRefusedDetails::ModelUnavailable {
                definition_id,
                provider_name,
                model_id: Some(model_id),
            },
        ));
    }
    // Only a run can choose speed or session options. Check those choices against
    // the same provider and model as the rest of this binding.
    if let Some(Some(speed)) = &request.output_speed {
        providers
            .check_capability(&provider_name, DriverCapabilityFlag::OutputSpeed)
            .map_err(DriverError::from)?;
        let descriptor = providers
            .descriptor(&provider_name)
            .map_err(DriverError::from)?;
        ProviderAxisInvalid::check_output_speed(
            agent_id,
            speed.as_str(),
            &models,
            model_id.as_str(),
            larger_window.is_some(),
            descriptor.standard_output_speed,
        )
        .map_err(DriverError::from)?;
    }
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
            std::iter::once(&bindings.default)
                .chain(&bindings.overrides)
                .find_map(|binding| match binding {
                    AgentListedProviderBinding::Supported(row) if row.provider_name == provider => {
                        Some(row)
                    }
                    AgentListedProviderBinding::Supported(_)
                    | AgentListedProviderBinding::Unsupported(_) => None,
                })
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

// The account used to list the models also pays for this run, even if the current mark moves.
async fn resolve_account(
    pool: &DatabaseReadPool,
    definition_id: Option<AgentDefinitionId>,
    provider: ProviderId,
    pin: Option<ProviderAccountId>,
) -> Result<ProviderAccountId, AgentResolutionError> {
    pool.read(ReadLength::Short, move |reader| {
        let Some(account) = pin else {
            return Ok(select_current_account(reader, &provider)?.into_required()?);
        };
        if query_registered_account(reader, &account)?.is_some_and(|row| row.provider == provider) {
            Ok(account)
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
