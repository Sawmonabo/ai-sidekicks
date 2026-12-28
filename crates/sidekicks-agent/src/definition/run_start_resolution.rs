//! Resolve a saved agent or a General step before the start is recorded. A running agent uses the
//! resulting snapshot even if someone edits its definition.

use std::error::Error;
use std::path::Path;

use sidekicks_contracts::agent::definition::binding::{AgentBindingOverrides, ProviderToken};
use sidekicks_contracts::agent::definition::refusal::AgentDefinitionResolutionRefusedCode;
use sidekicks_contracts::agent::definition::{
    AgentDefinitionId, AgentId, AgentNativeAccess, AgentNativeRole, AgentResolvedConfiguration,
    ToolName,
};
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::{Place, PlacedPath};
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::item::{
    WorkflowStepAgentResolutionError, WorkflowStepAgentResolutionRefusedDetails, WorkflowStepError,
    WorkflowStepUncodedError,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::callback_tool::SessionCallbacks;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::read::{McpProbeScope, McpServersReadRequest};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_control::{CreateSessionParams, SessionAccountPin};
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, DatabaseReadPool};
use sidekicks_workspace::wsl::native_place;

use super::resolver::{configured_bindings, resolve_binding, select_binding};
use super::store::{AgentDefinitionStore, AgentDefinitionStoreError};
use super::tool_catalog::find_unlisted_tools;
use crate::errors::AgentDefinitionRefusal;
use crate::session_pack::session_scope;

/// Why an agent could not start. A resolution refusal identifies the exact input it could not use.
#[derive(Debug, thiserror::Error)]
pub enum AgentResolutionError {
    /// The saved definition is absent or its file is gone.
    #[error(transparent)]
    Definition(#[from] AgentDefinitionRefusal),
    /// The registry or one of its stored fields could not be read.
    #[error("The saved sidekicks could not be read.")]
    Unreadable(#[source] Box<dyn Error + Send + Sync>),
    /// A provider, model, account or tool is unavailable.
    #[error("{}", resolution_message(.0))]
    Refused(WorkflowStepAgentResolutionRefusedDetails),
    /// General has no saved provider.
    #[error("Choose a provider for General.")]
    MissingProvider,
    /// The name chosen in the bridge belonged to a different saved target.
    #[error("The Sidekick’s provider changed. Choose it again.")]
    TargetChanged,
    /// The account registry could not be read.
    #[error("The provider accounts could not be read.")]
    Account(#[from] rusqlite::Error),
    /// The database could not serve the account read.
    #[error("The provider accounts could not be read.")]
    Pool(#[from] DatabaseReadError),
    /// The driver could not supply the requested settings.
    #[error(transparent)]
    Provider(#[from] DriverError),
    /// The run's folder cannot be sent to the driver.
    #[error("The sidekick's folder could not be read.")]
    Folder(#[from] sidekicks_contracts::wire::text::TextError),
}

impl AgentResolutionError {
    /// Keeps actionable resolution details on a refused session or agent start.
    pub fn into_refusal(self) -> DomainError {
        let refusal = DomainError::new(self.to_string(), self.code());
        if let Self::Refused(details) = self {
            refusal.with_detail(details)
        } else if let Self::Provider(DriverError::Refused(reason)) = self {
            *reason
        } else {
            refusal.with_source(self)
        }
    }

    /// The refusal code for a request that starts this agent.
    pub fn code(&self) -> RefusalCode {
        match self {
            Self::Definition(reason) => reason.code(),
            Self::Unreadable(_) => RefusalCode::AgentDefinitionUnreadable,
            Self::Refused(_) => RefusalCode::AgentDefinitionResolutionRefused,
            Self::MissingProvider
            | Self::TargetChanged
            | Self::Provider(DriverError::ProviderAxisInvalid(_)) => {
                RefusalCode::AgentProviderAxisInvalid
            }
            Self::Provider(DriverError::Refused(refusal)) => refusal.code,
            Self::Provider(_) | Self::Folder(_) | Self::Account(_) | Self::Pool(_) => {
                RefusalCode::ProviderUnavailable
            }
        }
    }

    /// Keeps the refusal and its details together on the step that requested the agent.
    pub fn into_step_error(self) -> WorkflowStepError {
        let message =
            NonEmptyText::new(self.to_string()).expect("each resolution error has a message");
        if let Self::Refused(details) = self {
            WorkflowStepError::AgentResolution(WorkflowStepAgentResolutionError {
                message,
                node_id: None,
                item_index: None,
                code: AgentDefinitionResolutionRefusedCode::Value,
                details,
            })
        } else {
            WorkflowStepError::Uncoded(WorkflowStepUncodedError {
                message,
                node_id: None,
                item_index: None,
                code: None,
                details: None,
            })
        }
    }
}

/// An independent run takes its resolved account for the run. A session keeps only an explicit
/// account pin in its live binding so it can follow a later change to the current account.
pub enum AgentResolutionTarget {
    /// The saved definition leading a new conversation.
    Lead(AgentDefinitionId),
    /// An independent helper or workflow step, including General.
    Run(SessionId, Option<AgentDefinitionId>),
    /// A bridge choice names a configured binding at the selected revision.
    Bridge(SessionId, AgentDefinitionId, WireInstant),
}

/// The name and description the lead reads when choosing a saved helper for a task.
pub async fn helper_description(
    pool: &DatabaseReadPool,
    session_id: SessionId,
    definition_id: AgentDefinitionId,
    provider: Option<ProviderToken>,
) -> Result<(ToolName, String), AgentResolutionError> {
    let saved = read_available(pool, definition_id, Some(session_id)).await?;
    select_binding(Some(&saved), provider)?;
    Ok((saved.fields.name, saved.fields.description))
}

pub(super) async fn read_available(
    pool: &DatabaseReadPool,
    definition_id: AgentDefinitionId,
    session_id: Option<SessionId>,
) -> Result<super::store::StoredDefinition, AgentResolutionError> {
    let stored = AgentDefinitionStore::read_existing(pool, definition_id)
        .await
        .map_err(|error| match error {
            AgentDefinitionStoreError::Refused(reason) => AgentResolutionError::Definition(reason),
            failure @ (AgentDefinitionStoreError::Canceled
            | AgentDefinitionStoreError::Pool(_)
            | AgentDefinitionStoreError::Database(_)
            | AgentDefinitionStoreError::Json(_)
            | AgentDefinitionStoreError::Write(_)
            | AgentDefinitionStoreError::DeleteFile { .. }) => {
                AgentResolutionError::Unreadable(Box::new(failure))
            }
        })?;
    if let Some(session_id) = session_id
        && !stored.place.shared()
    {
        let (project, distribution) = session_scope(pool, session_id)
            .await
            .map_err(AgentResolutionError::Unreadable)?;
        if stored.place.distribution != distribution
            || stored.place.project_id.is_some() && stored.place.project_id != project
        {
            return Err(AgentDefinitionRefusal::NotFound { definition_id }.into());
        }
    }
    if stored.is_orphaned {
        return Err(AgentDefinitionRefusal::NotFound { definition_id }.into());
    }
    Ok(stored)
}

// Provider files and plugin entries keep their original names. A portable
// copy can acquire a suffix where its packed name belongs to another role.
fn capture_native_settings(
    providers: &ProviderRegistry,
    stored: &super::store::StoredDefinition,
) -> Result<(Option<AgentNativeRole>, Option<AgentNativeAccess>), AgentResolutionError> {
    let Some(native) = &stored.fields.native else {
        return Ok((None, None));
    };
    let provider = &native.access.provider_name;
    let Ok(driver) = providers.lookup(provider) else {
        return Ok((None, Some(native.access.clone())));
    };
    // A provider may supply a default model but use portable tool names.
    let access = driver
        .native_callback_selector()
        .map(|_| native.access.clone());
    let name = if stored.place.origin.native_to(provider) {
        super::pack::native_name(&stored.place.origin, stored.fields.name.as_str())
    } else {
        let Some(name) = providers.session_packs.port().and_then(|library| {
            library.published_role_name(provider, stored.definition_id, &stored.updated_at)
        }) else {
            return Ok((None, access));
        };
        name
    };
    let role = driver
        .native_role(
            name,
            &stored.fields.description,
            native,
            stored.source_revision.as_deref(),
        )
        .map_err(AgentResolutionError::Provider)?;
    Ok((role, access))
}

/// The snapshot and any location required by the saved definition.
pub struct ResolvedAgent {
    /// The agent to record in the session.
    pub agent: AgentSubscribeEntry,
    /// Shared definitions can start anywhere the chosen provider is installed.
    pub place: Option<Place>,
    /// A project definition is local to its project.
    pub project_id: Option<ProjectId>,
}

/// Resolves the provider, model and paying account and snapshots the instructions, goal and tool
/// list. Check the list against the composed opening with [`prepare_agent_tools`] before writing.
pub async fn resolve_agent(
    pool: &DatabaseReadPool,
    providers: &ProviderRegistry,
    start: AgentResolutionTarget,
    binding: Option<AgentBindingOverrides>,
) -> Result<ResolvedAgent, AgentResolutionError> {
    let (definition, session_id) = match start {
        AgentResolutionTarget::Lead(id) => (Some(id), None),
        AgentResolutionTarget::Run(session, id) => (id, Some(session)),
        AgentResolutionTarget::Bridge(session, id, _) => (Some(id), Some(session)),
    };
    let agent_id = AgentId::try_from(mint_uuid_v7()).expect("a minted UUID is an agent id");
    let saved = match definition {
        Some(definition_id) => {
            let stored = read_available(pool, definition_id, session_id).await?;
            if let AgentResolutionTarget::Bridge(_, _, revision) = &start {
                let selected = binding
                    .as_ref()
                    .and_then(|request| request.provider_name.as_ref())
                    .map(ProviderToken::as_str);
                if revision != &stored.updated_at
                    || !configured_bindings(&stored.fields.bindings)
                        .any(|row| Some(row.provider_name.as_str()) == selected)
                {
                    return Err(AgentResolutionError::TargetChanged);
                }
            }
            Some(stored)
        }
        None => None,
    };
    let (mut binding, pin) = resolve_binding(
        pool,
        providers,
        agent_id,
        saved.as_ref(),
        binding.unwrap_or_default(),
    )
    .await?;
    let place = saved
        .as_ref()
        .filter(|stored| !stored.place.shared())
        .and_then(|stored| {
            stored
                .place
                .distribution
                .clone()
                .map(Place::Wsl)
                .or_else(native_place)
        });
    let project_id = saved.as_ref().and_then(|stored| stored.place.project_id);
    let (native_role, native_access) = match &saved {
        Some(stored) => capture_native_settings(providers, stored)?,
        None => (None, None),
    };
    let (name, resolved_configuration) = match saved {
        Some(stored) => (
            stored.fields.name.clone(),
            Some(AgentResolvedConfiguration {
                resolved_from_definition_id: Some(stored.definition_id),
                native_role,
                native_access,
                resolved_binding: binding.clone(),
                accent_hue: stored.fields.accent_hue,
                tool_allowlist: stored.fields.tool_allowlist,
                hooks: stored.fields.hooks,
                memory_scope: stored.fields.memory_scope,
                memory_name: stored
                    .fields
                    .memory_scope
                    .map(|_| super::memory::memory_name(&stored.place.origin, &stored.fields.name)),
                turn_cap: stored.fields.turn_cap,
                instructions: stored.fields.instructions,
                goal: stored.fields.goal,
            }),
        ),
        None => (
            ToolName::new("General".to_owned()).expect("General is a valid name"),
            None,
        ),
    };
    if matches!(start, AgentResolutionTarget::Lead(_)) && pin == SessionAccountPin::FollowsCurrent {
        binding.provider_account_id = None;
    }
    let agent = AgentSubscribeEntry {
        agent_id,
        name,
        binding,
        observed_effort: None,
        observed_output_speed: None,
        observed_options: None,
        pending_switch: None,
        resolved_configuration,
        ancestry: Vec::new(),
        created_at: WireInstant::now(),
    };
    Ok(ResolvedAgent {
        agent,
        place,
        project_id,
    })
}

/// Checks the saved list against the complete catalog before restricting callback tools.
/// Fails when a tool is missing or the driver cannot read the catalog.
pub async fn prepare_agent_tools(
    pool: &DatabaseReadPool,
    providers: &ProviderRegistry,
    agent: &AgentSubscribeEntry,
    opening: &mut CreateSessionParams,
    working_directory: &Path,
) -> Result<(), AgentResolutionError> {
    let allowed = check_agent_tools(pool, providers, agent, opening, working_directory).await?;
    if let Some(tools) = &mut opening.callback_tools {
        tools.restrict(|name| allowed.allows(name));
    }
    Ok(())
}

/// A checked callback selection. A workflow adds its own grants only within the
/// provider's exclusions. Unconfigured defaults do not grant a workflow callback.
pub struct AgentToolSelection<'a> {
    tools: Option<&'a [ToolName]>,
    native: Option<(
        &'a sidekicks_contracts::agent::definition::AgentNativeAccess,
        sidekicks_provider::driver::native_helpers::NativeCallbackSelector,
    )>,
}

impl AgentToolSelection<'_> {
    fn allows(&self, name: &str) -> bool {
        match self.native {
            Some((access, selector)) => selector.select(access, self.tools, name).is_some(),
            None => self
                .tools
                .is_none_or(|tools| tools.iter().any(|tool| tool.as_str() == name)),
        }
    }

    /// A wired callback is a separate grant, still subject to the provider's exclusions.
    /// Return its name in the opening's tool list, which may be qualified.
    pub fn workflow_callback(&self, name: &str, granted: bool) -> Option<String> {
        if sidekicks_provider::driver::agent_run::is_task_control(name)
            || (!granted && (self.tools.is_none() || !self.allows(name)))
        {
            return None;
        }
        match self.native {
            Some((access, selector)) => selector.select(access, None, name),
            None => Some(name.to_owned()),
        }
    }
}

/// Checks the saved tool list against the complete opening. Workflow callers apply their
/// pinned tool connections separately, after the definition passes this check.
pub async fn check_agent_tools<'a>(
    pool: &DatabaseReadPool,
    providers: &ProviderRegistry,
    agent: &'a AgentSubscribeEntry,
    opening: &CreateSessionParams,
    working_directory: &Path,
) -> Result<AgentToolSelection<'a>, AgentResolutionError> {
    let saved = agent.resolved_configuration.as_ref();
    let tools = saved.and_then(|saved| saved.tool_allowlist.as_deref());
    let mut selection = AgentToolSelection {
        tools,
        native: None,
    };
    let Some(saved) = saved else {
        return Ok(selection);
    };
    if let Some(access) = saved
        .native_access
        .as_ref()
        .filter(|access| access.provider_name == agent.binding.provider_name)
        && let Some(selector) = providers
            .lookup(&agent.binding.provider_name)
            .map_err(DriverError::from)?
            .native_callback_selector()
    {
        selection.native = Some((access, selector));
        return Ok(selection);
    }
    let Some(allowlist) = tools.filter(|list| !list.is_empty()) else {
        return Ok(selection);
    };
    let definition = saved.resolved_from_definition_id;
    let provider = &agent.binding.provider_name;
    let descriptor = providers.descriptor(provider).map_err(DriverError::from)?;
    let callbacks = opening
        .callback_tools
        .as_ref()
        .map(SessionCallbacks::allowed)
        .unwrap_or_default();
    let mut servers = Vec::new();
    if let Some(composed) = &opening.tool_servers {
        servers.extend(
            composed
                .iter()
                .map(|server| server.binding.server_name().clone()),
        );
    } else {
        if find_unlisted_tools(allowlist, descriptor, callbacks, &servers).is_none() {
            return Ok(selection);
        }
        // Providers that load servers themselves have no composed table. Ask for declarations
        // only if the list contains a name outside the built-in and callback tool sets.
        let driver = providers.lookup(provider).map_err(DriverError::from)?;
        let (_, place) = session_scope(pool, opening.session_id)
            .await
            .map_err(AgentResolutionError::Unreadable)?;
        let reading = driver
            .read_mcp_servers(McpServersReadRequest {
                attached_roots: vec![PlacedPath {
                    path: FilesystemPath::new(working_directory.to_string_lossy().into_owned())?,
                    place,
                }],
                provider_account_ids: vec![opening.provider_account_id.clone()],
                is_refresh: false,
                sign_in_check: None,
                asks_plugin_verdicts: false,
                plugin_checks: Vec::new(),
                probe: McpProbeScope::None,
                emulated_local_bindings: Vec::new(),
            })
            .await?;
        for server in reading.declarations.iter().chain(
            reading
                .account_servers
                .iter()
                .flat_map(|account| account.declarations.as_deref().unwrap_or_default()),
        ) {
            let name = server.binding.server_name();
            if !servers.contains(name) {
                servers.push(name.clone());
            }
        }
    }
    if let Some(missing) = find_unlisted_tools(allowlist, descriptor, callbacks, &servers) {
        return Err(AgentResolutionError::Refused(
            WorkflowStepAgentResolutionRefusedDetails::AllowlistUnrealizable {
                definition_id: definition,
                tool_names: missing.tool_names,
                supported_tool_names: missing.supported_tool_names,
            },
        ));
    }
    Ok(selection)
}

fn resolution_message(reason: &WorkflowStepAgentResolutionRefusedDetails) -> String {
    match reason {
        WorkflowStepAgentResolutionRefusedDetails::ProviderUnsupported {
            unsupported_provider_name,
            ..
        } => format!(
            "This sidekick names {}, which this app doesn't run. Use another provider instead?",
            unsupported_provider_name.as_str(),
        ),
        WorkflowStepAgentResolutionRefusedDetails::ModelUnavailable {
            provider_name,
            model_id: Some(model),
            ..
        } => {
            format!("{provider_name} doesn't offer {}.", model.as_str())
        }
        WorkflowStepAgentResolutionRefusedDetails::ModelUnavailable {
            provider_name,
            model_id: None,
            ..
        } => {
            format!("Choose a model for {provider_name}.")
        }
        WorkflowStepAgentResolutionRefusedDetails::AccountUnavailable {
            provider_account_id,
            ..
        } => {
            format!("Account {} is unavailable.", provider_account_id.as_str())
        }
        WorkflowStepAgentResolutionRefusedDetails::AllowlistUnrealizable { tool_names, .. } => {
            let names = tool_names
                .as_slice()
                .iter()
                .map(ToolName::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            format!("The following tools are unavailable. {names}")
        }
    }
}
