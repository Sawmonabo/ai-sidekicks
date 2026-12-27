//! A shared pack per project and provider. The daemon prepares the files once for a revision
//! before the driver installs or reloads them. Previous projects stay in the exclusion index
//! across daemon starts because a provider keeps its installed copies.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, RwLock, Weak};

use futures::future::BoxFuture;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::driver::commands::ProviderCommandBinding;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::QueuedSkillPick;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::skill::{SkillListEntry, SkillListResponse};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::{HelperServer, PackAgent};
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::driver::session_control::SubagentDefinition;
use sidekicks_provider::driver::session_pack::{
    MARKETPLACE_PREFIX, NativeAgentRead, SessionPackSource, SkillGrant, SkillPack, SkillPreparation,
};
use sidekicks_store::data_folder::session_packs_folder;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::call_form::{enabled_on, plugin_for};
use super::registry::plugin_skill_id;
use super::visibility::skill_disabled;
use super::{SkillLibrary, refresh};
use crate::plugin::PluginRoot;
use crate::session_pack::OWN_PLUGIN;
use crate::wsl::{self, Descriptors, Work};
use sidekicks_contracts::agent::definition::{AgentDefinitionId, AgentDefinitionOrigin};
use sidekicks_ipc::registry::HandlerError;

mod copies;

#[derive(Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
struct Scope {
    provider: ProviderId,
    project: Option<ProjectId>,
    place: Option<WslPlace>,
}

impl Scope {
    // Only this session's provider switches enter its grants, revision and guest request.
    fn resolve(&self, entry: &SkillListEntry) -> Option<SkillListEntry> {
        let shared = entry.origin == AgentDefinitionOrigin::Ours && entry.project_id.is_none();
        if entry.orphaned
            || (!shared && self.place != entry.place)
            || (entry.project_id.is_some() && entry.project_id != self.project)
        {
            return None;
        }
        let mut entry = entry.clone();
        let disabled = skill_disabled(&entry, &self.provider, self.project);
        entry.project_visibility.clear();
        entry.disabled_in_provider.clear();
        if disabled {
            entry.disabled_in_provider.push(self.provider.clone());
        }
        // A native skill switched off here still contributes the session's own off switch.
        let native = entry.plugin_name.is_none() && plugin_for(&entry, &self.provider).is_none();
        (native || enabled_on(&entry, &self.provider)).then_some(entry)
    }
}

struct Prepared {
    list: Weak<SkillListResponse>,
    pack: Weak<SkillPack>,
    plugin_revision: String,
}

#[derive(Default)]
struct PreparedPacks {
    by_scope: HashMap<Scope, Prepared>,
    installed: HashMap<Option<WslPlace>, Arc<RwLock<BTreeSet<String>>>>,
}

struct PackLibrary {
    skills: Weak<SkillLibrary>,
    reads: Arc<DatabaseReadPool>,
    data_folder: PathBuf,
    prepared: Arc<Mutex<PreparedPacks>>,
    changed: tokio::sync::watch::Sender<()>,
}

/// Registers the drivers' pack source and coalesces subsequent changes until daemon shutdown.
pub fn register_skill_packs(
    skills: &Arc<SkillLibrary>,
    ports: &DriverPorts,
    reads: Arc<DatabaseReadPool>,
    data_folder: PathBuf,
    stop: CancellationToken,
) {
    let (changed, incoming) = tokio::sync::watch::channel(());
    let packs = Arc::new(PackLibrary {
        changed,
        skills: Arc::downgrade(skills),
        reads,
        data_folder,
        prepared: Arc::default(),
    });
    ports
        .session_packs
        .register(packs)
        .expect("the daemon registers the pack source once");
    tokio::spawn(refresh::observe_providers(
        Arc::downgrade(skills),
        incoming,
        stop,
    ));
}

impl SessionPackSource for PackLibrary {
    fn agents(
        &self,
        session_id: SessionId,
        provider: ProviderId,
    ) -> BoxFuture<'_, Result<Vec<PackAgent>, DriverError>> {
        Box::pin(async move {
            let skills = self
                .library()
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
            let scope = self.scope(session_id, provider).await?;
            crate::definition::pack::other_agents(
                session_id,
                scope.project,
                &scope.provider,
                &skills,
            )
            .await
            .map_err(DriverError::Internal)
        })
    }

    fn published_role_name(
        &self,
        provider: &ProviderId,
        definition_id: AgentDefinitionId,
        revision: &WireInstant,
    ) -> Option<String> {
        let registry = self.library().ok()?.agents.get()?.upgrade()?;
        let entry = registry.published(definition_id).ok()?;
        if entry.updated_at != *revision {
            return None;
        }
        entry
            .call_forms
            .as_map()
            .get(provider)?
            .iter()
            .find(|form| &form.target_provider == provider)
            .map(|form| form.identifier.as_str().to_owned())
    }

    fn role_servers(
        &self,
        session_id: SessionId,
        provider: ProviderId,
        definition_id: AgentDefinitionId,
        revision: String,
    ) -> BoxFuture<'_, Result<Vec<HelperServer>, DriverError>> {
        Box::pin(async move {
            let skills = self
                .library()
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
            crate::definition::pack::role_servers(
                &self.reads,
                &skills,
                session_id,
                provider,
                definition_id,
                &revision,
            )
            .await
            .map_err(DriverError::Internal)
        })
    }

    fn native_agents(
        &self,
        session_id: SessionId,
        binding: ProviderCommandBinding,
        working_folder: PathBuf,
        purpose: NativeAgentRead,
    ) -> BoxFuture<'_, Result<Vec<SubagentDefinition>, DriverError>> {
        Box::pin(async move {
            let skills = self
                .library()
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
            let provider = binding.provider_name.clone();
            let scope = if purpose == NativeAgentRead::PlanHandoff {
                self.stored_scope(session_id, provider).await?
            } else {
                self.scope(session_id, provider).await?
            };
            let guest = if let Some(place) = scope.place
                && purpose != NativeAgentRead::PlanHandoff
            {
                let guests = skills.guests.lock().await;
                let active = guests
                    .get(&place)
                    .ok_or_else(|| DriverError::Internal("The distribution stopped.".into()))?;
                Some((place, active.mounted.clone()))
            } else {
                None
            };
            crate::definition::pack::native_agents(
                &self.reads,
                session_id,
                scope.project,
                &binding,
                &skills,
                &self.data_folder,
                &working_folder,
                purpose,
                guest
                    .as_ref()
                    .map(|(place, mounted)| (place, mounted.as_path())),
            )
            .await
            .map_err(DriverError::Internal)
        })
    }

    fn plugins_installed(&self) {
        if let Some(library) = self.skills.upgrade() {
            library.refresh_packs();
        }
    }

    fn skills_changed(&self) {
        self.changed.send_replace(());
    }

    fn select_skills(
        &self,
        session_id: SessionId,
        provider: ProviderId,
    ) -> BoxFuture<'_, Result<SkillPreparation<'_>, DriverError>> {
        Box::pin(async move {
            let scope = self.scope(session_id, provider).await?;
            let prepare: SkillPreparation<'_> = Box::pin(async move {
                self.prepare(scope)
                    .await
                    .map_err(|error| DriverError::Internal(Box::new(error)))
            });
            Ok(prepare)
        })
    }
}

impl PackLibrary {
    async fn stored_scope(
        &self,
        session_id: SessionId,
        provider: ProviderId,
    ) -> Result<Scope, DriverError> {
        let (project, place) = crate::session_pack::session_scope(&self.reads, session_id)
            .await
            .map_err(DriverError::Internal)?;
        Ok(Scope {
            provider,
            project,
            place,
        })
    }

    async fn scope(
        &self,
        session_id: SessionId,
        provider: ProviderId,
    ) -> Result<Scope, DriverError> {
        let scope = self.stored_scope(session_id, provider).await?;
        if let Some(place) = &scope.place {
            let library = self
                .library()
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
            library
                .activate(place)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
        }
        Ok(scope)
    }

    fn library(&self) -> io::Result<Arc<SkillLibrary>> {
        self.skills
            .upgrade()
            .ok_or_else(|| io::Error::other("the skill library is closed"))
    }

    async fn prepare(&self, scope: Scope) -> io::Result<Arc<SkillPack>> {
        let mut prepared = Arc::clone(&self.prepared).lock_owned().await;
        let library = self.library()?;
        let list = library.list();
        if let Some(previous) = prepared.by_scope.get(&scope)
            && previous.list.ptr_eq(&Arc::downgrade(&list))
            && let Some(pack) = previous.pack.upgrade()
        {
            return Ok(pack);
        }
        let sigil = library
            .providers()
            .descriptor(&scope.provider)
            .map_err(io::Error::other)?
            .skill_call_sigil;
        let origins: Vec<_> = library
            .providers()
            .drivers()
            .filter(|(id, _)| *id != &scope.provider)
            .map(|(id, _)| id.as_str().to_owned())
            .chain([OWN_PLUGIN.to_owned()])
            .collect();
        let target = scope.clone();
        let snapshot = Arc::clone(&list);
        let (entries, origins, revision, plugin_revision) =
            tokio::task::spawn_blocking(move || {
                let entries: Vec<_> = snapshot
                    .skills
                    .iter()
                    .filter_map(|entry| target.resolve(entry))
                    .collect();
                let mut copied = blake3::Hasher::new();
                serde_json::to_writer(&mut copied, &origins)?;
                let mut all = blake3::Hasher::new();
                for entry in &entries {
                    serde_json::to_writer(&mut all, entry)?;
                    if plugin_for(entry, &target.provider).is_some() {
                        serde_json::to_writer(
                            &mut copied,
                            &(
                                &entry.folder_path,
                                &entry.folder_revision,
                                &entry.call_forms,
                            ),
                        )?;
                    }
                }
                let plugin_revision = copied.finalize().to_hex().to_string();
                all.update(plugin_revision.as_bytes());
                let revision = all.finalize().to_hex().to_string();
                Ok::<_, io::Error>((entries, origins, revision, plugin_revision))
            })
            .await
            .map_err(io::Error::other)??;
        let mut previous = prepared.by_scope.get_mut(&scope);
        if let Some(previous) = previous.as_deref_mut()
            && let Some(pack) = previous.pack.upgrade()
            && pack.revision == revision
        {
            previous.list = Arc::downgrade(&list);
            return Ok(pack);
        }
        let previous_revision = previous.map(|last| last.plugin_revision.clone());
        let (data, mounted) = if let Some(place) = &scope.place {
            let guests = library.guests.lock().await;
            let guest = guests
                .get(place)
                .ok_or_else(|| io::Error::other("The distribution stopped."))?;
            (guest.data.clone(), Some(guest.mounted.clone()))
        } else {
            (self.data_folder.clone(), None)
        };
        let plugins = library.plugin_roots(scope.place.as_ref()).await;
        let expected = plugin_revision.clone();
        let build = Build {
            scope: scope.clone(),
            previous_revision,
            revision,
            plugin_revision,
            plugins,
            origins,
            entries,
            data,
            mounted,
            sigil: sigil.to_owned(),
            read_installed: !prepared.installed.contains_key(&scope.place),
        };
        // Keep the writer lock while a copy is still running, even if its caller goes away.
        tokio::spawn(async move {
            let (mut pack, installed) =
                wsl::execute(&library.spawner, scope.place.as_ref(), vec![], build)
                    .await
                    .map_err(io::Error::other)?;
            pack.installed = Arc::clone(
                prepared
                    .installed
                    .entry(scope.place.clone())
                    .or_insert_with(|| Arc::new(RwLock::new(installed))),
            );
            pack.installed
                .write()
                .expect("reserving plugin IDs cannot panic")
                .extend(
                    pack.plugins
                        .keys()
                        .map(|plugin| format!("{plugin}@{}", pack.name)),
                );
            let pack = Arc::new(pack);
            if pack.plugin_revision == expected {
                prepared.by_scope.insert(
                    scope,
                    Prepared {
                        list: Arc::downgrade(&list),
                        pack: Arc::downgrade(&pack),
                        plugin_revision: expected,
                    },
                );
            } else {
                // A source changed during publication. Retry from the list next time,
                // including when the watcher has not delivered the change yet.
                prepared.by_scope.remove(&scope);
            }
            Ok(pack)
        })
        .await
        .map_err(io::Error::other)?
    }
}

/// The effective skills and plugin inputs for a single session scope.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Build {
    scope: Scope,
    previous_revision: Option<String>,
    revision: String,
    plugin_revision: String,
    plugins: Vec<PluginRoot>,
    origins: Vec<String>,
    entries: Vec<SkillListEntry>,
    data: PathBuf,
    mounted: Option<PathBuf>,
    sigil: String,
    read_installed: bool,
}

impl Work for Build {
    const KIND: wsl::Kind = wsl::Kind::Pack;
    type Output = (SkillPack, BTreeSet<String>);

    async fn run(self, _: Descriptors) -> Result<Self::Output, HandlerError> {
        tokio::task::spawn_blocking(move || self.build())
            .await
            .map_err(super::refusal::internal)?
            .map_err(super::refusal::internal)
    }
}

impl Build {
    fn build(self) -> io::Result<(SkillPack, BTreeSet<String>)> {
        let Self {
            scope,
            previous_revision,
            revision,
            plugin_revision,
            plugins,
            origins,
            entries,
            data,
            mounted,
            sigil,
            read_installed,
        } = self;
        let root = session_packs_folder(&data);
        let installed = if read_installed {
            copies::installed_ids(&root)?
        } else {
            BTreeSet::new()
        };
        let place = scope.place.as_ref();
        let name = format!(
            "{MARKETPLACE_PREFIX}{}",
            blake3::hash(&serde_json::to_vec(&scope)?).to_hex()
        );
        let folder = root.join(&name);
        let installed_plugins = plugins
            .iter()
            .filter(|plugin| plugin.provider == scope.provider)
            .flat_map(|plugin| {
                plugin.skills.iter().filter_map(move |folder| {
                    plugin_skill_id(plugin, folder, place).map(|id| (id, plugin.id.as_str()))
                })
            })
            .collect::<HashMap<_, _>>();
        let mut pack = SkillPack {
            marketplace: folder.join(".agents/plugins/marketplace.json"),
            name,
            revision,
            plugin_revision,
            plugins: origins
                .into_iter()
                .map(|origin| (origin.clone(), folder.join("plugins").join(origin)))
                .collect::<BTreeMap<_, _>>(),
            ..SkillPack::default()
        };
        for entry in &entries {
            let installed_id = installed_plugins.get(&entry.skill_id).copied();
            add_skill(&mut pack, entry, &scope.provider, installed_id);
        }
        if previous_revision.as_ref() != Some(&pack.plugin_revision) {
            copies::publish(&folder, &mut pack, &entries, &sigil, mounted.as_deref())?;
        }
        Ok((pack, installed))
    }
}

fn add_skill(
    pack: &mut SkillPack,
    entry: &SkillListEntry,
    provider: &ProviderId,
    installed_id: Option<&str>,
) {
    if entry.plugin_name.is_some() && installed_id.is_none() {
        return;
    }
    let plugin = plugin_for(entry, provider);
    let name = entry.name.as_str();
    if plugin.is_none() && entry.plugin_name.is_none() {
        if entry
            .availability
            .as_slice()
            .iter()
            .any(|pick| pick.provider == *provider && !pick.available)
        {
            pack.disabled_paths
                .push(PathBuf::from(entry.folder_path.as_str()).join("SKILL.md"));
            pack.disabled_names.insert(name.to_owned());
        } else {
            // A project entry follows a global entry. Name-only switches prefer the project.
            pack.disabled_names.remove(name);
        }
    }
    if !enabled_on(entry, provider) {
        return;
    }
    let forms = entry.call_forms.as_slice();
    if let Some(form) = forms.iter().find(|form| &form.provider == provider) {
        let plugin = plugin.map(str::to_owned);
        if let Some(origin) = &plugin {
            pack.plugins.entry(origin.clone()).or_insert_with(|| {
                pack.marketplace
                    .ancestors()
                    .nth(3)
                    .expect("the marketplace has a root")
                    .join("plugins")
                    .join(origin)
            });
        }
        pack.grants.push(SkillGrant {
            source: QueuedSkillPick {
                place: entry.place.clone(),
                name: entry.name.clone(),
                folder_path: entry.folder_path.clone(),
            },
            command: form.call_form.as_str().to_owned(),
            alternatives: forms
                .iter()
                .map(|item| item.call_form.as_str().to_owned())
                .collect(),
            plugin,
            installed_plugin_id: installed_id.map(str::to_owned),
        });
    }
}
