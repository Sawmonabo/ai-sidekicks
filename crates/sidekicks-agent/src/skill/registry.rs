//! One list, assembled from file metadata, stable records and evidence keyed by entry path.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::agent::definition::{AgentDefinitionOrigin, ProviderLoadErrors};
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::skill::{SkillId, SkillListEntry, SkillListResponse};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::resolver::select_current_account;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_workspace::project::records::AttachedProjectRoot;

use super::call_form::assign_call_forms;
use super::folder::{ENTRY, read_row};
use super::record::{RECORDS, Record, read_records};
use super::refusal::internal;
use super::roots::{AccountHomes, Root, folders};
use super::{Refresh, SkillLibrary};
use crate::definition::file::load_failure;
use crate::plugin::PluginRoot;

impl SkillLibrary {
    /// Rebuilds changed rows under the library lock, then publishes a single complete snapshot.
    pub(super) async fn reload(
        &self,
        roots: &mut Vec<Root>,
        refresh: Refresh,
    ) -> Result<(), HandlerError> {
        let projects = self.attached().await?;
        let records = read_records(&self.reads).await?;
        let homes = self.accounts().await?;
        let home = self.home.clone();
        let locations = self.locations.clone();
        let providers = Arc::clone(&self.providers);
        let previous = roots.clone();
        let listed = self.list();
        let plugins = self.plugins.roots();
        let (new_roots, mut discovery) = tokio::task::spawn_blocking(move || {
            let changed = match &refresh {
                Refresh::Files(paths) => Some(paths.as_slice()),
                Refresh::Provider | Refresh::Plugins => None,
            };
            let next = match changed {
                Some(paths) => locations.discover(&home, &projects, &previous, paths),
                None => previous,
            };
            let mut discovery = Discovery {
                records,
                entries: Vec::new(),
                writes: Vec::new(),
            };
            discovery.walk(&next, &providers, &listed, changed)?;
            let read_all_plugins =
                matches!(refresh, Refresh::Plugins) || changed.is_some_and(<[PathBuf]>::is_empty);
            discovery.read_plugins(
                &plugins,
                &providers,
                (!read_all_plugins).then_some(listed.as_ref()),
            );
            apply_settings(&mut discovery.entries, &providers, &homes, &projects)?;
            Ok::<_, HandlerError>((next, discovery))
        })
        .await
        .map_err(internal)??;
        if !discovery.writes.is_empty() {
            self.writer
                .write(discovery.writes)
                .await
                .map_err(internal)?;
        }
        self.apply_reports(&mut discovery.entries, &new_roots).await;
        assign_call_forms(&self.providers, &mut discovery.entries);
        *roots = new_roots;
        let next = SkillListResponse {
            skills: discovery.entries,
        };
        self.listed.send_if_modified(move |previous| {
            if **previous == next {
                return false;
            }
            *previous = Arc::new(next);
            true
        });
        Ok(())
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
                        homes.insert(provider.clone(), account.credential_home.path().to_owned());
                    }
                }
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(homes)
            })
            .await
            .map_err(internal)
    }

    async fn apply_reports(&self, entries: &mut [SkillListEntry], roots: &[Root]) {
        if entries.iter().all(|entry| entry.orphaned) {
            return;
        }
        let paths: HashMap<PathBuf, usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| !entry.orphaned)
            .map(|(index, entry)| (Self::folder(entry).join(ENTRY), index))
            .collect();
        for (provider, driver) in self.providers.drivers() {
            for root in roots.iter().filter(|root| root.provider.is_none()) {
                let Some(cwd) = root.path.parent().and_then(Path::parent) else {
                    continue;
                };
                let reports = match driver.skill_load_reports(cwd.to_owned()).await {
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
                    if entry.project_id != root.project {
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
    writes: Vec<WriteStatement>,
}

/// A provider and install-relative path identify a read-only skill across plugin upgrades.
pub(super) fn plugin_skill_id(plugin: &PluginRoot, folder: &Path) -> Option<SkillId> {
    let relative = folder.strip_prefix(&plugin.folder).ok()?;
    let mut hash = blake3::Hasher::new();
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
        providers: &ProviderRegistry,
        cached: Option<&SkillListResponse>,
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
                let Some(id) = plugin_skill_id(plugin, folder) else {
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
                let mut record = Record::new(folder.clone(), Some(plugin.provider.clone()), None);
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
        providers: &ProviderRegistry,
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
                let mut record = if let Some(existing) = self.records.remove(&folder) {
                    existing
                } else {
                    let fresh = Record::new(folder.clone(), root.provider.clone(), root.project);
                    self.writes.push(fresh.save());
                    fresh
                };
                if record.orphaned
                    || record.project != root.project
                    || record.provider != root.provider
                {
                    record.project = root.project;
                    record.provider.clone_from(&root.provider);
                    record.orphaned = false;
                    self.writes.push(record.save());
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
                self.writes
                    .push(RECORDS.orphan(record.id.text().as_str(), &record.folder));
            }
            self.entries.push(read_row(record, providers)?);
        }
        Ok(())
    }
}

fn apply_settings(
    entries: &mut [SkillListEntry],
    providers: &ProviderRegistry,
    homes: &AccountHomes,
    projects: &[AttachedProjectRoot],
) -> Result<(), HandlerError> {
    for (provider, _) in providers.drivers() {
        let Some(rules) = providers.descriptor(provider)?.skill_files else {
            continue;
        };
        let Some(disabled) = rules.disabled_names else {
            continue;
        };
        let home = homes.get(provider).map(PathBuf::as_path);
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
                    home,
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
    Ok(())
}
