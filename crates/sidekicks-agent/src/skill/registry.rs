//! One list, assembled from file metadata, stable records and evidence keyed by entry path.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::wsl::{self, Descriptors, Work};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::definition::{AgentDefinitionOrigin, ProviderLoadErrors};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::skill::{SkillId, SkillListEntry, SkillListResponse};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::resolver::select_current_account;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_store::database::connection::read_pool::ReadLength;

use sidekicks_workspace::project::records::AttachedProjectRoot;

use super::call_form::assign_call_forms;
use super::folder::{ENTRY, read_row};
use super::record::{Record, read_records};
use super::refusal::internal;
use super::roots::{AccountHomes, Locations, Root, folders};
use super::{Refresh, SkillLibrary};
use crate::definition::file::load_failure;
use crate::plugin::PluginRoot;

#[derive(Serialize, Deserialize)]
pub(crate) struct Read {
    home: PathBuf,
    place: Option<WslPlace>,
    projects: Vec<AttachedProjectRoot>,
    previous: Vec<Root>,
    records: HashMap<PathBuf, Record>,
    listed: SkillListResponse,
    plugins: Vec<PluginRoot>,
    refresh: Refresh,
    homes: AccountHomes,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Snapshot {
    roots: Vec<Root>,
    entries: Vec<SkillListEntry>,
    writes: Vec<Record>,
}

impl Work for Read {
    const KIND: wsl::Kind = wsl::Kind::Skills;
    type Output = Snapshot;

    async fn run(self, providers: Descriptors) -> Result<Snapshot, HandlerError> {
        let Self {
            home,
            place,
            projects,
            previous,
            records,
            listed,
            plugins,
            refresh,
            homes,
        } = self;
        tokio::task::spawn_blocking(move || {
            let changed = match &refresh {
                Refresh::Files(paths) => Some(paths.as_slice()),
                Refresh::Provider | Refresh::Plugins => None,
            };
            let mut roots = match changed {
                Some(paths) => {
                    Locations::new(&providers, &home).discover(&home, &projects, &previous, paths)
                }
                None => previous,
            };
            if place.is_some() {
                roots.retain(|root| root.provider.is_some() || root.project.is_some());
                for root in &mut roots {
                    root.place.clone_from(&place);
                }
            }
            let mut discovery = Discovery {
                records,
                entries: Vec::new(),
                writes: Vec::new(),
            };
            discovery.walk(&roots, &providers, &listed, changed)?;
            let read_all_plugins =
                matches!(refresh, Refresh::Plugins) || changed.is_some_and(<[PathBuf]>::is_empty);
            discovery.read_plugins(
                &plugins,
                &providers,
                (!read_all_plugins).then_some(&listed),
                place.as_ref(),
            );
            apply_settings(&mut discovery.entries, &providers, &homes, &projects, &home);
            Ok::<_, HandlerError>(Snapshot {
                roots,
                entries: discovery.entries,
                writes: discovery.writes,
            })
        })
        .await
        .map_err(internal)?
    }
}

impl SkillLibrary {
    /// Reconciles one disk. No path from another distribution enters its scan.
    pub(super) async fn reload(
        &self,
        roots: &mut Vec<Root>,
        place: Option<&WslPlace>,
        refresh: Refresh,
    ) -> Result<(), HandlerError> {
        let home = if let Some(place) = place {
            let guests = self.guests.lock().await;
            let Some(guest) = guests.get(place) else {
                return Ok(());
            };
            guest.home.clone()
        } else {
            self.home.clone()
        };
        let listed = self.list();
        let read = Read {
            home: home.clone(),
            place: place.cloned(),
            projects: self.attached(place).await?,
            previous: roots
                .iter()
                .filter(|root| root.place.as_ref() == place)
                .cloned()
                .collect(),
            records: read_records(&self.reads, place).await?,
            listed: SkillListResponse {
                skills: listed
                    .skills
                    .iter()
                    .filter(|row| row.place.as_ref() == place)
                    .cloned()
                    .collect(),
            },
            plugins: self.plugin_roots(place).await,
            refresh,
            homes: self.accounts().await?,
        };
        let Snapshot {
            roots: new_roots,
            mut entries,
            writes,
        } = wsl::execute(&self.spawner, place, self.descriptors.clone(), read).await?;
        if !writes.is_empty() {
            self.writer
                .write(writes.iter().map(Record::save).collect())
                .await
                .map_err(internal)?;
        }
        self.apply_reports(&mut entries, &new_roots, place, &home)
            .await;
        roots.retain(|root| root.place.as_ref() != place);
        roots.extend(new_roots);
        entries.extend(
            listed
                .skills
                .iter()
                .filter(|row| row.place.as_ref() != place)
                .cloned(),
        );
        self.publish(entries);
        Ok(())
    }

    pub(super) fn publish(&self, mut entries: Vec<SkillListEntry>) {
        entries.sort_by(|a, b| {
            let key =
                |entry: &SkillListEntry| entry.place.as_ref().map(|p| p.distro.as_str().to_owned());
            key(a).cmp(&key(b))
        });
        assign_call_forms(&self.providers, &mut entries);
        let next = SkillListResponse { skills: entries };
        self.listed.send_if_modified(move |previous| {
            if **previous == next {
                return false;
            }
            *previous = Arc::new(next);
            true
        });
    }

    /// The homes whose visibility settings are in effect and need watching.
    pub(super) async fn accounts(&self) -> Result<AccountHomes, HandlerError> {
        let providers = Arc::clone(&self.providers);
        self.reads
            .read(ReadLength::Short, move |connection| {
                let mut homes = HashMap::new();
                for (provider, _) in providers.drivers() {
                    if let CurrentProviderAccount::Current(id) =
                        select_current_account(connection, provider)?
                        && let Some(account) = query_registered_account(connection, &id)?
                    {
                        homes.insert(provider.clone(), account.account_id);
                    }
                }
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(homes)
            })
            .await
            .map_err(internal)
    }

    async fn apply_reports(
        &self,
        entries: &mut [SkillListEntry],
        roots: &[Root],
        place: Option<&WslPlace>,
        home: &Path,
    ) {
        if entries.iter().all(|entry| entry.orphaned) {
            return;
        }
        let paths: HashMap<PathBuf, usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| !entry.orphaned)
            .map(|(index, entry)| (wsl::child(place, Self::folder(entry), ENTRY), index))
            .collect();
        for (provider, driver) in self.providers.drivers() {
            let projects = roots
                .iter()
                .filter(|root| root.provider.is_none())
                .filter_map(|root| Some((Some(root.project?), root.path.parent()?.parent()?)));
            for (project, cwd) in std::iter::once((None, home)).chain(projects) {
                let reports = match driver
                    .skill_load_reports(cwd.to_owned(), place.cloned())
                    .await
                {
                    Ok(reports) => reports,
                    Err(error) => {
                        tracing::warn!(%error, provider = provider.as_str(), "Could not read skill load reports");
                        continue;
                    }
                };
                for report in reports {
                    let Some(&index) = paths.get(&report.path) else {
                        continue;
                    };
                    let entry = &mut entries[index];
                    if entry.project_id != project {
                        continue;
                    }
                    if !report.enabled && !entry.disabled_in_provider.contains(provider) {
                        entry.disabled_in_provider.push(provider.clone());
                    }
                    if let Some(error) = report.error {
                        let mut failures = entry.load_errors.as_slice().to_vec();
                        if let Some(prior) = failures
                            .iter_mut()
                            .find(|failure| &failure.provider == provider)
                        {
                            if prior.reason.as_str() != error {
                                *prior = load_failure(
                                    provider,
                                    &format!("{} · {error}", prior.reason.as_str()),
                                );
                            }
                        } else {
                            failures.push(load_failure(provider, &error));
                        }
                        entry.load_errors =
                            ProviderLoadErrors::new(failures).expect("one failure per provider");
                    }
                }
            }
        }
    }
}

struct Discovery {
    records: HashMap<PathBuf, Record>,
    entries: Vec<SkillListEntry>,
    writes: Vec<Record>,
}

/// A provider and install-relative path identify a read-only skill across plugin upgrades.
pub(super) fn plugin_skill_id(
    plugin: &PluginRoot,
    folder: &Path,
    place: Option<&WslPlace>,
) -> Option<SkillId> {
    let relative = folder.strip_prefix(&plugin.folder).ok()?;
    let mut hash = blake3::Hasher::new();
    if let Some(place) = place {
        hash.update(place.distro.as_str().as_bytes());
        hash.update(&[0]);
    }
    hash.update(plugin.provider.as_str().as_bytes());
    hash.update(&[0]);
    hash.update(plugin.id.as_str().as_bytes());
    hash.update(&[0]);
    hash.update(relative.as_os_str().as_encoded_bytes());
    let mut bytes = [0; 16];
    hash.finalize_xof().fill(&mut bytes);
    let uuid = uuid::Builder::from_custom_bytes(bytes).into_uuid();
    Some(SkillId::try_from(uuid).expect("a custom UUID identifies the plugin skill"))
}

impl Discovery {
    fn read_plugins(
        &mut self,
        plugins: &[PluginRoot],
        providers: &[&ProviderDescriptor],
        cached: Option<&SkillListResponse>,
        place: Option<&WslPlace>,
    ) {
        let existing = cached
            .into_iter()
            .flat_map(|list| &list.skills)
            .filter(|entry| {
                entry.origin == AgentDefinitionOrigin::Plugin
                    && entry.load_errors.as_slice().is_empty()
            })
            .map(|entry| (entry.skill_id, entry))
            .collect::<HashMap<_, _>>();
        let mut seen = HashSet::new();
        for plugin in plugins {
            for folder in &plugin.skills {
                let Some(id) = plugin_skill_id(plugin, folder, place) else {
                    tracing::warn!(path=%folder.display(), "A plugin skill is outside its installation");
                    continue;
                };
                if !seen.insert(id) {
                    continue;
                }
                if let Some(&row) = existing.get(&id)
                    && SkillLibrary::folder(row) == folder
                {
                    let mut entry = row.clone();
                    entry.disabled_in_provider.clear();
                    self.entries.push(entry);
                    continue;
                }
                let mut record = Record::new(
                    folder.clone(),
                    place.cloned(),
                    Some(plugin.provider.clone()),
                    None,
                );
                record.id = id;
                match read_row(&record, providers) {
                    Ok(mut row) => {
                        let Ok(name) = FreeFormText::new(plugin.name.as_str().to_owned()) else {
                            tracing::warn!(path=%folder.display(), "The plugin name exceeds the call form limit");
                            continue;
                        };
                        row.origin = AgentDefinitionOrigin::Plugin;
                        row.origin_provider = None;
                        row.plugin_name = Some(name);
                        self.entries.push(row);
                    }
                    Err(error) => {
                        tracing::warn!(%error, path=%folder.display(), "Cannot read the plugin skill");
                    }
                }
            }
        }
    }

    fn walk(
        &mut self,
        roots: &[Root],
        providers: &[&ProviderDescriptor],
        listed: &SkillListResponse,
        changed: Option<&[PathBuf]>,
    ) -> Result<(), HandlerError> {
        let old: HashMap<_, _> = listed
            .skills
            .iter()
            .filter(|entry| entry.origin != AgentDefinitionOrigin::Plugin)
            .map(|entry| (SkillLibrary::folder(entry), entry))
            .collect();
        let mut seen = HashSet::new();
        for root in roots {
            let touched = |folder: &Path| {
                changed.is_some_and(|paths| {
                    paths.is_empty()
                        || paths
                            .iter()
                            .any(|path| folder.starts_with(path) || path.starts_with(folder))
                })
            };
            let children = if touched(&root.path)
                || !old.keys().any(|path| path.starts_with(&root.path)) && changed.is_some()
            {
                match folders(root) {
                    Ok(children) => children,
                    Err(error) => {
                        tracing::warn!(%error, path=%root.path.display(), "Cannot read the skill root");
                        self.records.retain(|path, _| !path.starts_with(&root.path));
                        continue;
                    }
                }
            } else {
                listed
                    .skills
                    .iter()
                    .filter(|row| {
                        row.origin != AgentDefinitionOrigin::Plugin
                            && !row.orphaned
                            && SkillLibrary::folder(row).starts_with(&root.path)
                    })
                    .map(|row| SkillLibrary::folder(row).to_owned())
                    .collect()
            };
            for folder in children {
                if !seen.insert(folder.clone()) {
                    continue;
                }
                let mut record = match self.records.remove(&folder) {
                    Some(existing) => existing,
                    None => {
                        let fresh = Record::new(
                            folder.clone(),
                            root.place.clone(),
                            root.provider.clone(),
                            root.project,
                        );
                        self.writes.push(fresh.clone());
                        fresh
                    }
                };
                if record.orphaned
                    || record.project != root.project
                    || record.provider != root.provider
                {
                    record.project = root.project;
                    record.provider.clone_from(&root.provider);
                    record.orphaned = false;
                    self.writes.push(record.clone());
                }
                let cached = old.get(folder.as_path()).filter(|entry| {
                    entry.skill_id == record.id
                        && !entry.orphaned
                        && entry.load_errors.as_slice().is_empty()
                        && entry.project_id == record.project
                        && entry.icon == record.icon
                        && !touched(&folder)
                });
                let entry = if let Some(previous) = cached {
                    let mut entry = (*previous).clone();
                    entry.availability = record.availability(providers);
                    entry.disabled_in_provider.clear();
                    entry
                } else {
                    match read_row(&record, providers) {
                        Ok(entry) => entry,
                        Err(error) => {
                            tracing::warn!(%error, path=%record.folder.display(), "Cannot read this skill folder");
                            continue;
                        }
                    }
                };
                self.entries.push(entry);
            }
        }
        let mut missing = self.records.values_mut().collect::<Vec<_>>();
        missing.sort_by(|left, right| left.folder.cmp(&right.folder));
        for record in missing {
            // A detached project, a missing volume or an unavailable root has no authority
            // to mark its entire collection gone.
            if !roots
                .iter()
                .any(|root| root.project == record.project && root.provider == record.provider)
                || match record.folder.join(ENTRY).try_exists() {
                    Ok(exists) => exists,
                    Err(error) => {
                        tracing::warn!(%error, path=%record.folder.display(), "Cannot confirm a missing skill");
                        true
                    }
                }
            {
                continue;
            }
            if !record.orphaned {
                record.orphaned = true;
                self.writes.push(record.clone());
            }
            self.entries.push(read_row(record, providers)?);
        }
        Ok(())
    }
}

fn apply_settings(
    entries: &mut [SkillListEntry],
    providers: &[&ProviderDescriptor],
    homes: &AccountHomes,
    projects: &[AttachedProjectRoot],
    personal: &Path,
) {
    let data = sidekicks_store::data_folder::data_folder(personal);
    for descriptor in providers {
        let provider = &descriptor.provider_id();
        let Some(rules) = descriptor.skill_files else {
            continue;
        };
        let Some(disabled) = rules.disabled_names else {
            continue;
        };
        let home = homes
            .get(provider)
            .map(|id| sidekicks_provider::account::credential_home::home_path(&data, id));
        let mut by_scope = HashMap::<Option<ProjectId>, HashSet<String>>::new();
        for entry in entries
            .iter_mut()
            .filter(|entry| entry.origin_provider.as_ref() == Some(provider) && !entry.orphaned)
        {
            let names = by_scope.entry(entry.project_id).or_insert_with(|| {
                let project = projects
                    .iter()
                    .find(|project| Some(project.project_id) == entry.project_id);
                disabled(
                    home.as_deref(),
                    project.map(|project| project.canonical_root.as_path()),
                )
                .into_iter()
                .collect()
            });
            if names.contains(entry.name.as_str()) {
                entry.disabled_in_provider.push(ProviderId::clone(provider));
            }
        }
    }
}
