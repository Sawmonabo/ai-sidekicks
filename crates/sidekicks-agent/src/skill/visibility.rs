//! A disk reads each changed settings file once. The host keeps only the switches, including
//! ones for names that may appear after the file was read.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::RwLockReadGuard;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::definition::ProjectProviderVisibility;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::skill::SkillListEntry;
use sidekicks_platforms::PathRules;
use sidekicks_provider::account::credential_home::home_path;
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_provider::driver::skill::{FileVisibility, ProviderSkillFiles};
use sidekicks_store::data_folder::data_folder;
use sidekicks_workspace::project::records::AttachedProjectRoot;

use super::roots::AccountHomes;
use super::{Refresh, SkillLibrary};
use crate::wsl;

#[derive(Default, PartialEq, Eq)]
struct Settings {
    account: FileVisibility,
    projects: BTreeMap<ProjectId, BTreeMap<usize, FileVisibility>>,
}

#[derive(Default)]
struct Disk {
    homes: AccountHomes,
    settings: HashMap<ProviderId, Settings>,
}

/// Settings for the native disk and each connected distribution.
#[derive(Default)]
pub(crate) struct Visibility {
    native: Disk,
    guests: HashMap<WslPlace, Disk>,
}

#[derive(Serialize, Deserialize)]
struct Change<T> {
    provider: ProviderId,
    project: Option<(ProjectId, usize)>,
    value: T,
}

/// The host selects the paths. Their owning disk returns just the provider switches.
#[derive(Serialize, Deserialize)]
pub(crate) struct Changes<T = Result<FileVisibility, String>> {
    replace: bool,
    files: Vec<Change<T>>,
}

/// The effective switch for the session, including any exception on a global row.
pub(super) fn skill_disabled(
    entry: &SkillListEntry,
    provider: &ProviderId,
    project: Option<ProjectId>,
) -> bool {
    entry
        .project_visibility
        .iter()
        .find(|choice| Some(choice.project_id) == project && &choice.provider == provider)
        .map_or_else(
            || entry.disabled_in_provider.contains(provider),
            |choice| choice.disabled,
        )
}

/// The account settings file watched and read on this disk.
pub(super) fn account_file(
    home: &Path,
    place: Option<&WslPlace>,
    homes: &AccountHomes,
    provider: &ProviderId,
    files: &ProviderSkillFiles,
) -> Option<PathBuf> {
    let name = Path::new(files.settings.first()?).file_name()?;
    let relative = home_path(&data_folder(Path::new("")), homes.get(provider)?).join(name);
    Some(wsl::child(
        place,
        home,
        &PathRules::NATIVE.posix_form(&relative),
    ))
}

impl Changes<PathBuf> {
    /// A plugin change does not invalidate settings. An ordinary edit names its own files.
    pub(super) fn select(
        refresh: &Refresh,
        providers: &[&ProviderDescriptor],
        homes: &AccountHomes,
        projects: &[AttachedProjectRoot],
        personal: &Path,
        place: Option<&WslPlace>,
    ) -> (Self, bool) {
        let Some(paths) = refresh.paths() else {
            return (
                Self {
                    replace: false,
                    files: Vec::new(),
                },
                false,
            );
        };
        let mut remaining: HashSet<_> = paths.iter().map(PathBuf::as_path).collect();
        let mut touched = |file: &Path| {
            paths.is_empty() || remaining.remove(file) || paths.iter().any(|p| file.starts_with(p))
        };
        let mut files = Vec::new();
        for descriptor in providers {
            let Some(rules) = descriptor
                .skill_files
                .filter(|rules| rules.read_visibility.is_some())
            else {
                continue;
            };
            let provider = descriptor.provider_id();
            if let Some(file) = account_file(personal, place, homes, &provider, &rules)
                && touched(&file)
            {
                files.push(Change {
                    provider: provider.clone(),
                    project: None,
                    value: file,
                });
            }
            for project in projects {
                for (index, relative) in rules.settings.iter().enumerate() {
                    let file = wsl::child(place, &project.canonical_root, relative);
                    if touched(&file) {
                        files.push(Change {
                            provider: provider.clone(),
                            project: Some((project.project_id, index)),
                            value: file,
                        });
                    }
                }
            }
        }
        (
            Self {
                replace: paths.is_empty(),
                files,
            },
            !paths.is_empty() && remaining.is_empty(),
        )
    }

    /// Return failures beside good reads so an inaccessible file cannot block the registry.
    pub(super) async fn read(self, providers: &[&ProviderDescriptor]) -> std::io::Result<Changes> {
        let mut files = Vec::with_capacity(self.files.len());
        for source in self.files {
            let read = providers
                .iter()
                .find(|descriptor| descriptor.provider_id() == source.provider)
                .and_then(|descriptor| descriptor.skill_files?.read_visibility)
                .ok_or_else(|| std::io::Error::other("Missing provider for registry settings"))?;
            files.push(Change {
                provider: source.provider,
                project: source.project,
                value: read(&source.value)
                    .await
                    .map_err(|error| format!("Could not read {}. {error}", source.value.display())),
            });
        }
        Ok(Changes {
            replace: self.replace,
            files,
        })
    }
}

impl Settings {
    fn file(&self, project: Option<(ProjectId, usize)>) -> Option<&FileVisibility> {
        match project {
            Some((id, index)) => self.projects.get(&id)?.get(&index),
            None => Some(&self.account),
        }
    }

    fn layers(&self, project: Option<ProjectId>) -> impl Iterator<Item = &FileVisibility> {
        project
            .and_then(|id| self.projects.get(&id))
            .into_iter()
            .flat_map(|files| files.values().rev())
            .chain([&self.account])
    }

    fn agent_disabled(&self, project: Option<ProjectId>, name: &str) -> bool {
        self.layers(project)
            .any(|file| file.all_agents_disabled || file.disabled_agents.contains(name))
    }

    fn disabled_and_exceptions(
        &self,
        provider: &ProviderId,
        project: Option<ProjectId>,
        disabled: impl Fn(Option<ProjectId>) -> bool,
    ) -> (bool, Vec<ProjectProviderVisibility>) {
        let base = disabled(project);
        let mut exceptions = Vec::new();
        if project.is_none() {
            for &project_id in self.projects.keys() {
                let disabled = disabled(Some(project_id));
                if disabled != base {
                    exceptions.push(ProjectProviderVisibility {
                        project_id,
                        provider: provider.clone(),
                        disabled,
                    });
                }
            }
        }
        (base, exceptions)
    }
}

impl Visibility {
    fn disk(&self, place: Option<&WslPlace>) -> Option<&Disk> {
        match place {
            None => Some(&self.native),
            Some(place) => self.guests.get(place),
        }
    }

    /// Last selections on this disk. A switch invalidates the old provider's evidence.
    pub(super) fn accounts(&self, place: Option<&WslPlace>) -> Option<&AccountHomes> {
        self.disk(place).map(|disk| &disk.homes)
    }

    /// Updates the watched switches and applies the same snapshot to the skill list.
    pub(super) fn apply_settings(
        &mut self,
        place: Option<&WslPlace>,
        homes: AccountHomes,
        changes: Changes,
        entries: &mut [SkillListEntry],
        failures: &mut Vec<String>,
    ) -> bool {
        let disk = match place {
            Some(place) => self.guests.entry(place.clone()).or_default(),
            None => &mut self.native,
        };
        let current = &mut disk.settings;
        let previous = changes.replace.then(|| std::mem::take(current));
        let mut changed = false;
        for change in changes.files {
            let value = match change.value {
                Ok(value) => value,
                Err(error) => {
                    failures.push(error);
                    // A partial pass already has the last value in place. A full pass
                    // keeps only failed files that still belong to the same account.
                    let Some(saved) = previous
                        .as_ref()
                        .filter(|_| homes.get(&change.provider) == disk.homes.get(&change.provider))
                        .and_then(|old| old.get(&change.provider))
                        .and_then(|old| old.file(change.project))
                    else {
                        continue;
                    };
                    saved.clone()
                }
            };
            let settings = current.entry(change.provider).or_default();
            match change.project {
                Some((id, index)) => {
                    let files = settings.projects.entry(id).or_default();
                    let previous = if value == FileVisibility::default() {
                        files.remove(&index)
                    } else {
                        files.insert(index, value)
                    };
                    let modified = previous.as_ref() != files.get(&index);
                    if files.is_empty() {
                        settings.projects.remove(&id);
                    }
                    changed |= modified;
                }
                None => {
                    changed |= settings.account != value;
                    settings.account = value;
                }
            }
        }
        disk.homes = homes;
        for entry in entries.iter_mut().filter(|entry| !entry.orphaned) {
            if let Some(provider) = &entry.origin_provider
                && let Some(settings) = current.get(provider)
            {
                let (disabled, exceptions) =
                    settings.disabled_and_exceptions(provider, entry.project_id, |project| {
                        settings
                            .layers(project)
                            .find_map(|file| file.skill_enabled.get(entry.name.as_str()))
                            == Some(&false)
                    });
                entry
                    .project_visibility
                    .retain(|choice| &choice.provider != provider);
                entry.project_visibility.extend(exceptions);
                if disabled {
                    if !entry.disabled_in_provider.contains(provider) {
                        entry.disabled_in_provider.push(provider.clone());
                    }
                } else {
                    entry.disabled_in_provider.retain(|id| id != provider);
                }
            }
        }
        previous.map_or(changed, |old| old != *current)
    }

    /// Release settings when their distribution disconnects.
    pub(super) fn retain_guests(&mut self, active: &[WslPlace]) {
        self.guests.retain(|place, _| active.contains(place));
    }

    fn settings(&self, place: Option<&WslPlace>, provider: &ProviderId) -> Option<&Settings> {
        self.disk(place)?.settings.get(provider)
    }

    /// A session checks only its own project, even when the definition is global.
    pub(crate) fn agent_disabled(
        &self,
        place: Option<&WslPlace>,
        provider: &ProviderId,
        project: Option<ProjectId>,
        name: &str,
    ) -> bool {
        self.settings(place, provider)
            .is_some_and(|settings| settings.agent_disabled(project, name))
    }

    /// A library row includes exceptions where a project denies a global helper.
    pub(crate) fn agent_visibility(
        &self,
        place: Option<&WslPlace>,
        provider: Option<&ProviderId>,
        project: Option<ProjectId>,
        name: &str,
    ) -> (bool, Vec<ProjectProviderVisibility>) {
        let Some(provider) = provider else {
            return (false, Vec::new());
        };
        let Some(settings) = self.settings(place, provider) else {
            return (false, Vec::new());
        };
        settings.disabled_and_exceptions(provider, project, |project| {
            settings.agent_disabled(project, name)
        })
    }
}

impl SkillLibrary {
    /// Holds one set of settings for a whole registry or session list.
    pub(crate) fn visibility(&self) -> RwLockReadGuard<'_, Visibility> {
        self.visibility
            .read()
            .expect("the registry owns the settings snapshot")
    }
}
