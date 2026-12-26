//! The saved agents a session offers through native helpers and the bridge.

use std::collections::BTreeMap;
use std::error::Error;
use std::path::Path;

use sidekicks_contracts::agent::definition::AgentDefinitionCallForm;
use sidekicks_contracts::agent::definition::binding::{AgentListedProviderBinding, INHERIT_MODEL};
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::driver::agent_run::memory::AgentMemory;
use sidekicks_provider::driver::native_helpers::PackAgent;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_control::SubagentDefinition;
use sidekicks_provider::driver::session_pack::NativeAgentRead;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;

use super::store::{AgentDefinitionStore, DefinitionOrigin, StoredDefinition};
use crate::session_pack::{OWN_PLUGIN, packed_name};
use crate::skill::SkillLibrary;

/// The identifier to use in a provider's pack and when addressing a saved agent.
pub fn qualified_name(provider: &ProviderId, name: &str) -> String {
    packed_name(OWN_PLUGIN, &format!("{provider}-{}", identifier(name)))
}

fn identifier(name: &str) -> String {
    let parts = name
        .split(|letter: char| !letter.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    if parts.is_empty() {
        // A name with no ASCII word still needs a distinct role.
        return blake3::hash(name.as_bytes()).to_hex().to_string();
    }
    parts.join("-").to_ascii_lowercase()
}

/// The role's name in the native agent list and the source of its memory folder name.
pub(super) fn native_name(origin: &DefinitionOrigin, name: &str) -> String {
    match origin {
        DefinitionOrigin::Ours => packed_name(OWN_PLUGIN, &identifier(name)),
        DefinitionOrigin::Provider(_) => name.to_owned(),
        DefinitionOrigin::Plugin(plugin) => packed_name(plugin.as_str(), name),
    }
}

/// Computes each mention from the same identifier the running agent's pack will contain.
pub(super) fn call_forms(
    providers: &ProviderRegistry,
    row: &StoredDefinition,
) -> Record<ProviderId, AgentDefinitionCallForm> {
    let Some(target) = row.fields.bindings.default.provider_name() else {
        return Record::default();
    };
    if providers.descriptor(target).is_err() {
        return Record::default();
    }
    let name = row.fields.name.as_str();
    let forms = providers
        .drivers()
        .map(|(provider, _)| {
            let identifier = if provider == target {
                native_name(&row.place.origin, name)
            } else {
                qualified_name(target, name)
            };
            let descriptor = providers
                .descriptor(provider)
                .expect("a registered provider");
            let mention = format!("{}{identifier}", descriptor.agent_call_prefix);
            (
                provider.clone(),
                AgentDefinitionCallForm {
                    identifier: NonEmptyText::new(identifier).expect("agent names are nonempty"),
                    text: NonEmptyText::new(mention).expect("agent names are nonempty"),
                },
            )
        })
        .collect();
    Record::new(forms).expect("provider ids are safe record keys")
}

async fn active_definitions(
    pool: &DatabaseReadPool,
    session_id: SessionId,
    project: Option<ProjectId>,
    library: &SkillLibrary,
    handoff: Option<&ProviderId>,
) -> Result<Vec<StoredDefinition>, Box<dyn Error + Send + Sync>> {
    let mut definitions = if handoff.is_some() {
        AgentDefinitionStore::list_for_handoff(pool, session_id).await?
    } else {
        AgentDefinitionStore::list(pool, Some(session_id)).await?
    };
    {
        let visibility = library.visibility();
        definitions.retain(|row| match &row.place.origin {
            DefinitionOrigin::Provider(provider) => !visibility.agent_disabled(
                row.place.distribution.as_ref(),
                provider,
                project,
                row.fields.name.as_str(),
            ),
            DefinitionOrigin::Ours | DefinitionOrigin::Plugin(_) => true,
        });
    }
    if let Some(provider) = handoff {
        for row in &definitions {
            if matches!(&row.place.origin, DefinitionOrigin::Provider(id) if id == provider)
                && row.fields.bindings.default.provider_name() == Some(provider)
                && row.source_path.extension().is_some_and(|ext| ext == "toml")
                && !row.load_errors.as_slice().is_empty()
                && !super::registry::scan::duplicate_name(row)
            {
                let registry = library
                    .agents
                    .get()
                    .and_then(std::sync::Weak::upgrade)
                    .ok_or("The agent registry stopped.")?;
                registry.check_role_source(row).await?;
            }
        }
        definitions.retain(|row| row.load_errors.as_slice().is_empty());
    }
    Ok(definitions)
}

/// Lists the session's active agents on other providers in identifier order, with project names
/// shadowing global names. Propagates a failed read of the registry.
pub(crate) async fn other_agents(
    pool: &DatabaseReadPool,
    session_id: SessionId,
    project: Option<ProjectId>,
    provider: &ProviderId,
    library: &SkillLibrary,
) -> Result<Vec<PackAgent>, Box<dyn Error + Send + Sync>> {
    let definitions = active_definitions(pool, session_id, project, library, None).await?;
    let mut agents = BTreeMap::new();
    for definition in definitions {
        let Some(target) = definition.fields.bindings.default.provider_name() else {
            continue;
        };
        if target == provider {
            continue;
        }
        let name = qualified_name(target, definition.fields.name.as_str());
        if definition.place.project_id.is_none() && agents.contains_key(&name) {
            continue;
        }
        let Ok(descriptor) = library.providers().descriptor(target) else {
            // A stored binding may name a provider no longer installed on this computer.
            continue;
        };
        agents.insert(
            name.clone(),
            PackAgent {
                name,
                display_name: definition.fields.name.as_str().to_owned(),
                description: definition.fields.description,
                definition_id: definition.definition_id,
                provider: target.clone(),
                provider_display_name: descriptor.name.to_owned(),
            },
        );
    }
    Ok(agents.into_values().collect())
}

/// Names and launch settings for native helpers. A project's definition wins over a global
/// definition of the same name. Propagates provider, registry and memory read failures.
#[expect(
    clippy::too_many_arguments,
    reason = "Memory follows the session's working folder and distribution."
)]
pub(crate) async fn native_agents(
    pool: &DatabaseReadPool,
    session_id: SessionId,
    project: Option<ProjectId>,
    provider: &ProviderId,
    library: &SkillLibrary,
    data_folder: &Path,
    working_folder: &Path,
    purpose: NativeAgentRead,
    guest: Option<(&sidekicks_contracts::place::WslPlace, &Path)>,
) -> Result<Vec<SubagentDefinition>, Box<dyn Error + Send + Sync>> {
    let driver = library.providers().lookup(provider)?;
    let handoff = (purpose == NativeAgentRead::PlanHandoff).then_some(provider);
    let definitions = active_definitions(pool, session_id, project, library, handoff).await?;
    let mut agents = BTreeMap::new();
    for definition in definitions {
        let fields = definition.fields;
        let AgentListedProviderBinding::Supported(binding) = fields.bindings.default else {
            continue;
        };
        if binding.provider_name != *provider {
            continue;
        }
        let name = native_name(&definition.place.origin, fields.name.as_str());
        if definition.place.project_id.is_none() && agents.contains_key(&name) {
            continue;
        }
        let mut memory = fields.memory_scope.map(|scope| {
            let memory_name = super::memory::memory_name(&definition.place.origin, &fields.name);
            let native = memory_name.as_str() == name
                && driver.uses_native_helper_memory(fields.tool_allowlist.as_deref());
            let folder =
                super::memory::memory_folder(data_folder, working_folder, &memory_name, scope);
            AgentMemory::new(fields.name.clone(), folder, scope, native)
        });
        if matches!(purpose, NativeAgentRead::Launch { auto_memory: true })
            && let Some(memory) = &mut memory
        {
            memory.enable(guest).await?;
        }
        let tools = fields.tool_allowlist.map(|tools| {
            tools
                .into_iter()
                .map(sidekicks_contracts::wire::text::FreeFormText::into_string)
                .collect()
        });
        let model = (binding.model_id.as_str() != INHERIT_MODEL
            || matches!(definition.place.origin, DefinitionOrigin::Ours))
        .then_some(binding.model_id);
        agents.insert(
            name.clone(),
            SubagentDefinition {
                name,
                prompt: fields.instructions,
                description: fields.description,
                model,
                tools,
                effort: binding.effort,
                turn_cap: fields.turn_cap,
                hooks: fields.hooks,
                memory,
            },
        );
    }
    Ok(agents.into_values().collect())
}
