//! The saved agents a session offers through native helpers and the bridge.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::path::Path;

use sidekicks_contracts::agent::definition::binding::INHERIT_MODEL;
use sidekicks_contracts::agent::definition::{
    AgentDefinitionCallForm, AgentDefinitionId, AgentDefinitionOrigin,
};
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::driver::commands::ProviderCommandBinding;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::driver::agent_run::memory::AgentMemory;
use sidekicks_provider::driver::native_helpers::{HelperServer, PackAgent};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_control::SubagentDefinition;
use sidekicks_provider::driver::session_pack::NativeAgentRead;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

use super::resolver::configured_bindings;
use super::store::{DefinitionOrigin, DefinitionPlace, StoredDefinition};
use crate::session_pack::{OWN_PLUGIN, packed_name};
use crate::skill::SkillLibrary;

type CallForms = Record<ProviderId, Vec<AgentDefinitionCallForm>>;

// Keep each complete definition only once, even when several bindings are callable.
struct ActiveDefinitions {
    sources: HashMap<AgentDefinitionId, StoredDefinition>,
    names: BTreeMap<String, Target>,
}

struct Target {
    definition_id: AgentDefinitionId,
    provider: ProviderId,
    origin: AgentDefinitionOrigin,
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

/// All the places where one spelling has been claimed. A project cannot consume
/// another project's names. A global definition authored here reaches every place.
#[derive(Default)]
struct Occupied<'a> {
    shared: bool,
    distributions: HashSet<Option<&'a WslPlace>>,
    globals: HashSet<Option<&'a WslPlace>>,
    projects: HashSet<ProjectId>,
}

impl<'a> Occupied<'a> {
    fn contains(&self, place: &DefinitionPlace) -> bool {
        let distribution = place.distribution.as_ref();
        self.shared
            || (place.shared() && !self.distributions.is_empty())
            || self.globals.contains(&distribution)
            || place.project_id.map_or_else(
                || self.distributions.contains(&distribution),
                |project| self.projects.contains(&project),
            )
    }

    fn claim(&mut self, place: &'a DefinitionPlace) {
        let distribution = place.distribution.as_ref();
        self.shared |= place.shared();
        self.distributions.insert(distribution);
        if let Some(project) = place.project_id {
            self.projects.insert(project);
        } else {
            self.globals.insert(distribution);
        }
    }
}

/// Reserve provider-native names first. A local version of the same definition
/// inherits its global alias. Other collisions get a suffix from the persistent
/// id, independent of scan order or memory folder. Publish once for every caller.
pub(super) fn call_forms(
    providers: &ProviderRegistry,
    rows: &[StoredDefinition],
) -> HashMap<AgentDefinitionId, CallForms> {
    let mut forms = HashMap::<_, BTreeMap<_, Vec<AgentDefinitionCallForm>>>::new();
    for (provider, _) in providers.drivers() {
        let prefix = &providers
            .descriptor(provider)
            .expect("a registered provider")
            .agent_call_prefix;
        let mut ordered = rows
            .iter()
            .flat_map(|row| {
                configured_bindings(&row.fields.bindings)
                    .enumerate()
                    .filter_map(move |(index, binding)| {
                        let target = &binding.provider_name;
                        providers.descriptor(target).ok()?;
                        let fixed = target == provider && row.place.origin.native_to(provider);
                        Some((row, target, fixed, index))
                    })
            })
            .collect::<Vec<_>>();
        ordered.sort_unstable_by_key(|(row, _, fixed, index)| {
            (
                !*fixed,
                !row.place.shared(),
                row.place.project_id.is_some(),
                row.definition_id,
                *index,
            )
        });
        let mut used = HashMap::<String, Occupied>::new();
        let mut globals = HashMap::new();
        for (row, target, fixed, _) in ordered {
            let place = &row.place;
            let raw = row.fields.name.as_str();
            let mut name = if fixed {
                native_name(&place.origin, raw)
            } else if provider == target {
                native_name(&DefinitionOrigin::Ours, raw)
            } else {
                packed_name(OWN_PLUGIN, &format!("{target}-{}", identifier(raw)))
            };
            if !row.is_orphaned && !row.load_failed_on(target) {
                let location = if place.origin == DefinitionOrigin::Ours {
                    None
                } else {
                    place.distribution.as_ref()
                };
                let key = (location, &place.origin, target, fold_name(raw));
                if !fixed
                    && place.project_id.is_some()
                    && let Some(global) = globals.get(&key)
                {
                    name.clone_from(global);
                } else if !fixed && used.get(&name).is_some_and(|slots| slots.contains(place)) {
                    let digest =
                        blake3::hash(row.definition_id.text().as_str().as_bytes()).to_hex();
                    name.push_str("--");
                    name.push_str(&digest[..16]);
                    while used.get(&name).is_some_and(|slots| slots.contains(place)) {
                        name.push('-');
                    }
                }
                if place.project_id.is_none() {
                    globals.insert(key, name.clone());
                }
                used.entry(name.clone()).or_default().claim(place);
            }
            let text = format!("{prefix}{name}");
            forms
                .entry(row.definition_id)
                .or_default()
                .entry(provider.clone())
                .or_default()
                .push(AgentDefinitionCallForm {
                    target_provider: target.clone(),
                    identifier: NonEmptyText::new(name).expect("agent names are nonempty"),
                    text: NonEmptyText::new(text).expect("agent names are nonempty"),
                });
        }
    }
    forms
        .into_iter()
        .map(|(id, names)| {
            (
                id,
                Record::new(names).expect("provider ids are safe record keys"),
            )
        })
        .collect()
}

async fn active_definitions(
    session_id: SessionId,
    project: Option<ProjectId>,
    provider: &ProviderId,
    library: &SkillLibrary,
    handoff: bool,
) -> Result<ActiveDefinitions, Box<dyn Error + Send + Sync>> {
    let registry = library
        .agents
        .get()
        .and_then(std::sync::Weak::upgrade)
        .ok_or("The agent registry stopped.")?;
    let (mut definitions, entries) = registry.session_entries(session_id).await?;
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
    if handoff {
        for row in &definitions {
            if matches!(&row.place.origin, DefinitionOrigin::Provider(id) if id == provider)
                && configured_bindings(&row.fields.bindings)
                    .any(|row| &row.provider_name == provider)
                && row.source_path.extension().is_some_and(|ext| ext == "toml")
                && row.load_failed_on(provider)
                && !super::registry::scan::duplicate_name(row)
            {
                registry.check_role_source(row).await?;
            }
        }
    }
    let mut selected = BTreeMap::new();
    let rows = definitions
        .into_iter()
        .map(|row| (row.definition_id, row))
        .collect::<HashMap<_, _>>();
    for entry in entries.iter() {
        let Some(row) = rows.get(&entry.definition_id) else {
            continue;
        };
        if row.is_orphaned || entry.updated_at != row.updated_at {
            continue;
        }
        let Some(forms) = entry.call_forms.as_map().get(provider) else {
            continue;
        };
        for form in forms {
            let target = &form.target_provider;
            if row.load_failed_on(target) {
                continue;
            }
            let name = form.identifier.as_str();
            if row.place.project_id.is_some() || !selected.contains_key(name) {
                selected.insert(
                    name.to_owned(),
                    Target {
                        definition_id: row.definition_id,
                        provider: target.clone(),
                        origin: entry.origin,
                    },
                );
            }
        }
    }
    Ok(ActiveDefinitions {
        sources: rows,
        names: selected,
    })
}

/// Lists the session's active agents on other providers in identifier order, with project names
/// shadowing global names. Propagates a failed read of the registry.
pub(crate) async fn other_agents(
    session_id: SessionId,
    project: Option<ProjectId>,
    provider: &ProviderId,
    library: &SkillLibrary,
) -> Result<Vec<PackAgent>, Box<dyn Error + Send + Sync>> {
    let definitions = active_definitions(session_id, project, provider, library, false).await?;
    let mut agents = Vec::new();
    for (name, entry) in definitions.names {
        let target = &entry.provider;
        if target == provider {
            continue;
        }
        let Ok(descriptor) = library.providers().descriptor(target) else {
            // A stored binding may name a provider no longer installed on this computer.
            continue;
        };
        let definition = &definitions.sources[&entry.definition_id];
        agents.push(PackAgent {
            name,
            display_name: definition.fields.name.as_str().to_owned(),
            description: definition.fields.description.clone(),
            definition_id: definition.definition_id,
            origin: entry.origin,
            project_id: definition.place.project_id,
            updated_at: definition.updated_at.clone(),
            provider: entry.provider,
            provider_display_name: descriptor.name.to_owned(),
        });
    }
    Ok(agents)
}

/// Reopen the private part of one explicitly chosen role. Names and newer
/// revisions never stand in for the selected source.
pub(crate) async fn role_servers(
    pool: &DatabaseReadPool,
    library: &SkillLibrary,
    session: SessionId,
    provider: ProviderId,
    definition_id: AgentDefinitionId,
    revision: &str,
) -> Result<Vec<HelperServer>, Box<dyn Error + Send + Sync>> {
    let row =
        super::run_start_resolution::read_available(pool, definition_id, Some(session)).await?;
    if !matches!(&row.place.origin, DefinitionOrigin::Provider(id) if *id == provider)
        || row.source_revision.as_deref() != Some(revision)
        || !row.fields.native.as_ref().is_some_and(|fields| {
            fields.has_inline_servers && fields.access.provider_name == provider
        })
    {
        return Err("The selected sidekick's tool servers changed.".into());
    }
    read_private_servers(library, &row).await
}

async fn read_private_servers(
    library: &SkillLibrary,
    definition: &StoredDefinition,
) -> Result<Vec<HelperServer>, Box<dyn Error + Send + Sync>> {
    let registry = library
        .agents
        .get()
        .and_then(std::sync::Weak::upgrade)
        .ok_or("The agent registry stopped.")?;
    let text = registry.selected_text(definition).await?;
    super::file::claude::scoped_servers(&text)
        .ok_or_else(|| "The selected sidekick's tool servers could not be read.".into())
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
    payer: &ProviderCommandBinding,
    library: &SkillLibrary,
    data_folder: &Path,
    working_folder: &Path,
    purpose: NativeAgentRead,
    guest: Option<(&sidekicks_contracts::place::WslPlace, &Path)>,
) -> Result<Vec<SubagentDefinition>, Box<dyn Error + Send + Sync>> {
    let provider = &payer.provider_name;
    let driver = library.providers().lookup(provider)?;
    let mut definitions = active_definitions(
        session_id,
        project,
        provider,
        library,
        purpose == NativeAgentRead::PlanHandoff,
    )
    .await?;
    let account = payer.provider_account_id.clone();
    let registered = pool
        .read(ReadLength::Short, move |reader| {
            Ok::<_, Box<dyn Error + Send + Sync>>(query_registered_account(reader, &account)?)
        })
        .await?;
    let Some(registered) = registered.filter(|account| account.provider == *provider) else {
        return Ok(Vec::new());
    };
    let mut agents = Vec::new();
    for (name, entry) in definitions.names {
        if entry.provider != *provider {
            continue;
        }
        let definition = definitions
            .sources
            .remove(&entry.definition_id)
            .ok_or("A sidekick has more than one binding for the same provider.")?;
        let Some(binding) = configured_bindings(&definition.fields.bindings)
            .find(|binding| binding.provider_name == *provider)
        else {
            continue;
        };
        // Native helpers share their parent's credentials. A provider's own unpinned
        // file inherits those credentials. An unpinned saved binding follows the mark.
        let inherits = definition.place.origin.native_to(provider);
        if !binding
            .provider_account_id
            .as_ref()
            .map_or(inherits || registered.is_default, |pin| {
                pin == &registered.account_id
            })
        {
            continue;
        }
        let native = definition
            .fields
            .native
            .clone()
            .filter(|options| options.access.provider_name == *provider);
        let servers = if native
            .as_ref()
            .is_some_and(|fields| fields.has_inline_servers)
            && purpose != NativeAgentRead::PlanHandoff
        {
            // An inline command belongs only to this definition's original verified source.
            if !matches!(&definition.place.origin, DefinitionOrigin::Provider(id) if id == provider)
            {
                continue;
            }
            Some(read_private_servers(library, &definition).await?)
        } else {
            native
                .as_ref()
                .and_then(|options| options.servers.as_ref())
                .map(|names| names.iter().cloned().map(HelperServer::Named).collect())
        };
        let model = (binding.model_id.as_str() != INHERIT_MODEL
            || (!inherits && native.is_none())
            || native
                .as_ref()
                .is_some_and(|options| options.explicit_inherit))
        .then(|| binding.model_id.clone());
        let effort = binding.effort.clone();
        let fields = definition.fields;
        let mut memory = fields.memory_scope.map(|scope| {
            let memory_name = super::memory::memory_name(&definition.place.origin, &fields.name);
            let native = memory_name.as_str() == name
                && driver.uses_native_helper_memory(
                    fields.tool_allowlist.as_deref(),
                    native
                        .as_ref()
                        .and_then(|options| options.access.disallowed_tools.as_deref()),
                );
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
        agents.push(SubagentDefinition {
            native,
            servers,
            name,
            prompt: fields.instructions,
            description: fields.description,
            model,
            tools,
            effort,
            turn_cap: fields.turn_cap,
            hooks: fields.hooks,
            memory,
        });
    }
    Ok(agents)
}
