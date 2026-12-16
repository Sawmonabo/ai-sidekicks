//! A shared pack per project and provider. The daemon prepares the files once for a revision
//! before the driver installs or reloads them. Previous projects stay in the exclusion index
//! across daemon starts because a provider keeps its installed copies.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, RwLock, Weak};

use futures::future::BoxFuture;
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::QueuedSkillPick;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::skill::{SkillListEntry, SkillListResponse};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::PackAgent;
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::driver::session_control::SubagentDefinition;
use sidekicks_provider::driver::session_pack::{
    MARKETPLACE_PREFIX, SessionPackSource, SkillGrant, SkillPack,
};
use sidekicks_store::data_folder::session_packs_folder;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{optional_text_column, place_column};
use sidekicks_workspace::project::records::session_project_sql;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::call_form::{enabled_on, plugin_for};
use super::registry::plugin_skill_id;
use super::{SkillLibrary, refresh};
use crate::session_pack::OWN_PLUGIN;

mod copies;

#[derive(PartialEq, Eq, Hash, serde::Serialize)]
struct Scope {
    provider: ProviderId,
    project: Option<ProjectId>,
    place: Option<WslPlace>,
}

impl Scope {
    fn includes(&self, entry: &SkillListEntry) -> bool {
        (entry.plugin_name.is_none() || enabled_on(entry, &self.provider))
            && self.place == entry.place
            && (entry.project_id.is_none() || entry.project_id == self.project)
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
    installed: Option<Arc<RwLock<BTreeSet<String>>>>,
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
        stop.clone(),
    ));
    tokio::spawn(refresh::watch_changes(
        Arc::downgrade(skills),
        skills.watch(),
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
            crate::definition::pack::other_agents(
                &self.reads,
                session_id,
                &provider,
                skills.providers(),
            )
            .await
            .map_err(DriverError::Internal)
        })
    }

    fn native_agents(
        &self,
        session_id: SessionId,
        provider: ProviderId,
        working_folder: PathBuf,
        auto_memory: bool,
    ) -> BoxFuture<'_, Result<Vec<SubagentDefinition>, DriverError>> {
        Box::pin(async move {
            let skills = self
                .library()
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
            crate::definition::pack::native_agents(
                &self.reads,
                session_id,
                &provider,
                skills.providers(),
                &self.data_folder,
                &working_folder,
                auto_memory,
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

    fn skills(
        &self,
        session_id: SessionId,
        provider: ProviderId,
    ) -> BoxFuture<'_, Result<Arc<SkillPack>, DriverError>> {
        Box::pin(async move {
            let scope = self
                .reads
                .read(ReadLength::Short, move |reader| {
                    let query = format!(
                        "SELECT {}, s.place FROM sessions s WHERE s.id = ?1",
                        session_project_sql("s.id")
                    );
                    Ok::<_, Box<dyn std::error::Error + Send + Sync>>(reader.query_row(
                        &query,
                        [session_id.to_string()],
                        |row| {
                            let project =
                                optional_text_column(row, 0, |text| ProjectId::new(&text))?;
                            let place = match place_column(row, 1)? {
                                Some(Place::Wsl(place)) => Some(place),
                                _ => None,
                            };
                            Ok(Scope {
                                provider,
                                project,
                                place,
                            })
                        },
                    )?)
                })
                .await
                .map_err(DriverError::Internal)?;
            self.prepare(scope)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))
        })
    }
}

impl PackLibrary {
    fn library(&self) -> io::Result<Arc<SkillLibrary>> {
        self.skills
            .upgrade()
            .ok_or_else(|| io::Error::other("the skill library is closed"))
    }

    async fn prepare(&self, scope: Scope) -> io::Result<Arc<SkillPack>> {
        let mut prepared = Arc::clone(&self.prepared).lock_owned().await;
        let library = self.library()?;
        let list = library.list();
        let previous = prepared.by_scope.get(&scope);
        if let Some(previous) = previous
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
        let root = session_packs_folder(&self.data_folder);
        let plugins = library.plugins().roots();
        let installed = prepared.installed.clone();
        let previous_revision = previous.map(|last| last.plugin_revision.clone());
        // Keep the writer inside the blocking task even if a waiting client disconnects.
        tokio::task::spawn_blocking(move || {
            let installed = match installed {
                Some(index) => index,
                None => Arc::new(RwLock::new(copies::installed_ids(&root)?)),
            };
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
                        plugin_skill_id(plugin, folder).map(|id| (id, plugin.id.as_str()))
                    })
                })
                .collect::<HashMap<_, _>>();
            let entries: Vec<_> = list
                .skills
                .iter()
                .filter(|entry| scope.includes(entry))
                .collect();
            let mut copied = blake3::Hasher::new();
            serde_json::to_writer(&mut copied, &origins)?;
            let mut all = blake3::Hasher::new();
            for entry in &entries {
                let native = plugin_for(entry, &scope.provider).is_none();
                if !entry.orphaned && (native || enabled_on(entry, &scope.provider)) {
                    serde_json::to_writer(&mut all, entry)?;
                    if !native {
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
            }
            let plugin_revision = copied.finalize().to_hex().to_string();
            all.update(plugin_revision.as_bytes());
            let revision = all.finalize().to_hex().to_string();
            let mut pack = SkillPack {
                marketplace: folder.join(".agents/plugins/marketplace.json"),
                name,
                installed,
                revision,
                plugin_revision,
                plugins: origins
                    .into_iter()
                    .map(|origin| (origin.clone(), folder.join("plugins").join(origin)))
                    .collect::<BTreeMap<_, _>>(),
                ..SkillPack::default()
            };
            for entry in entries.iter().copied().filter(|skill| !skill.orphaned) {
                let installed_id = installed_plugins.get(&entry.skill_id).copied();
                add_skill(&mut pack, entry, &scope.provider, installed_id);
            }
            if previous_revision.as_ref() != Some(&pack.plugin_revision) {
                copies::publish(&folder, &pack, &entries, sigil)?;
            }
            pack.installed
                .write()
                .expect("reserving plugin IDs cannot panic")
                .extend(
                    pack.plugins
                        .keys()
                        .map(|plugin| format!("{plugin}@{}", pack.name)),
                );
            let pack = Arc::new(pack);
            prepared.installed = Some(Arc::clone(&pack.installed));
            prepared.by_scope.insert(
                scope,
                Prepared {
                    list: Arc::downgrade(&list),
                    pack: Arc::downgrade(&pack),
                    plugin_revision: pack.plugin_revision.clone(),
                },
            );
            Ok(pack)
        })
        .await
        .map_err(io::Error::other)?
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
