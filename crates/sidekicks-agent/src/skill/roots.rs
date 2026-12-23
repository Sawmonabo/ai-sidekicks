//! Provider roots under the home and attached projects. Only a new project needs a complete
//! walk. Later changes arrive with their affected paths from the shared working-folder watch.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use sidekicks_contracts::agent::definition::AgentMemoryScope;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::real_path;
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_store::data_folder::data_folder;
use sidekicks_workspace::project::records::AttachedProjectRoot;
use walkdir::WalkDir;

use super::folder::ENTRY;
use super::refusal::internal;
use super::save::is_temporary;
use crate::definition::memory::memory_root;
use crate::definition::watch::RegistryRoot;
use sidekicks_provider::driver::agent_run::memory::MEMORY_FILE;

/// A skill root and its owner. The rank is the driver's order for names that occur twice.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct Root {
    pub(super) place: Option<WslPlace>,
    /// Where the folders live.
    pub(super) path: PathBuf,
    /// Absent for a home folder.
    pub(super) project: Option<ProjectId>,
    /// Absent for the app's own skills.
    pub(super) provider: Option<ProviderId>,
    /// Provider order among otherwise equivalent folders.
    rank: usize,
    depth: usize,
}

/// A project's relative skill root is also the destination used by the editor's preview.
pub const OWN_ROOT: &str = ".ai-sidekicks/skills";

#[derive(Clone)]
struct Location {
    provider: Option<ProviderId>,
    suffix: &'static str,
    depth: usize,
}

/// The root declarations in registration order.
#[derive(Clone)]
pub(super) struct Locations {
    home: Vec<Location>,
    roots: Vec<Location>,
    agents: Vec<&'static str>,
    project_memory: [PathBuf; 2],
    user_memory: PathBuf,
    settings: Vec<&'static str>,
}

impl Locations {
    /// Collects the facts once, without guessing any provider's paths.
    pub(super) fn new(providers: &[&ProviderDescriptor], personal: &Path) -> Self {
        let mut roots = vec![Location {
            provider: None,
            suffix: OWN_ROOT,
            depth: 1,
        }];
        let mut home = roots.clone();
        let mut settings = Vec::new();
        let mut agents = vec![".ai-sidekicks/agents"];
        for descriptor in providers {
            let provider = descriptor.provider_id();
            agents.extend_from_slice(descriptor.agent_roots);
            if let Some(files) = descriptor.skill_files {
                let location = |&suffix: &&'static str| Location {
                    provider: Some(provider.clone()),
                    suffix,
                    depth: files.folder_depth,
                };
                home.extend(files.home_roots.iter().map(location));
                roots.extend(files.project_roots.iter().map(location));
                settings.extend_from_slice(files.settings);
            }
        }
        let data = data_folder(personal);
        let project_memory = [AgentMemoryScope::Project, AgentMemoryScope::Local]
            .map(|scope| memory_root(&data, Path::new(""), scope));
        Self {
            project_memory,
            user_memory: memory_root(&data, personal, AgentMemoryScope::User),
            home,
            roots,
            settings,
            agents,
        }
    }

    /// The project watcher keeps these paths even when a project ignores local settings.
    pub(super) fn project_paths(&self) -> Vec<PathBuf> {
        self.roots
            .iter()
            .map(|root| &root.suffix)
            .chain(&self.agents)
            .chain(&self.settings)
            .map(PathBuf::from)
            .chain(self.project_memory.iter().cloned())
            .collect()
    }

    /// No project folder is created by discovery.
    pub(super) fn home_watch(&self, home: &Path, shared: bool) -> Vec<RegistryRoot> {
        self.home
            .iter()
            .map(|root| &root.suffix)
            .chain(&self.agents)
            .filter(|suffix| shared || !suffix.starts_with(".ai-sidekicks/"))
            .map(|suffix| RegistryRoot {
                path: home.join(suffix),
                is_created_when_missing: true,
            })
            .chain(shared.then(|| RegistryRoot {
                path: self.user_memory.clone(),
                is_created_when_missing: true,
            }))
            .collect()
    }

    /// A helper reads the index in its own folder. A replacement can also move the folder.
    pub(super) fn memory_changed(&self, paths: &[PathBuf]) -> bool {
        paths.iter().any(|path| {
            let under_memory = |folder: &Path| {
                folder == self.user_memory
                    || self
                        .project_memory
                        .iter()
                        .any(|root| folder.ends_with(root))
            };
            under_memory(path)
                || path.parent().is_some_and(under_memory)
                || path.ends_with(MEMORY_FILE)
                    && path
                        .parent()
                        .and_then(Path::parent)
                        .is_some_and(under_memory)
        })
    }

    /// Pass agent-file changes on to the definitions registry through the same watch.
    pub(super) fn definitions_changed(&self, paths: &[PathBuf]) -> bool {
        paths.is_empty()
            || paths.iter().any(|path| {
                path.ancestors()
                    .any(|ancestor| self.agents.iter().any(|suffix| ancestor.ends_with(suffix)))
            })
    }

    /// Paths that can change the result, including a moved or newly created directory.
    pub(super) async fn relevant(&self, paths: &[PathBuf]) -> bool {
        if paths.iter().any(|path| {
            path.ancestors().any(|ancestor| {
                self.roots
                    .iter()
                    .any(|root| ancestor.ends_with(root.suffix))
            }) || self.settings.iter().any(|suffix| path.ends_with(suffix))
                || self.roots.iter().any(|root| {
                    Path::new(root.suffix)
                        .parent()
                        .is_some_and(|part| path.ends_with(part))
                })
        }) {
            return true;
        }
        let paths = paths.to_owned();
        tokio::task::spawn_blocking(move || paths.iter().any(|path| path.is_dir()))
            .await
            .unwrap_or_else(|error| {
                tracing::error!(%error, "Cannot check for new skill folders");
                true
            })
    }

    /// Retains existing roots during a partial refresh. A subtree move can introduce several
    /// roots at once, so an arriving directory is walked from there only.
    pub(super) fn discover(
        &self,
        home: &Path,
        projects: &[AttachedProjectRoot],
        previous: &[Root],
        changed: &[PathBuf],
    ) -> Vec<Root> {
        let mut roots = Vec::new();
        self.at(home, None, &mut roots);
        for project in projects {
            let path = &project.canonical_root;
            if !path.is_dir() {
                continue;
            }
            let id = Some(project.project_id);
            self.at(path, id, &mut roots);
            if changed.is_empty() || !previous.iter().any(|root| root.project == id) {
                self.nested(path, path, project.project_id, &mut roots);
            } else {
                roots.extend(
                    previous
                        .iter()
                        .filter(|root| {
                            root.project == id
                                && root.path.starts_with(path)
                                && !changed.iter().any(|change| root.path.starts_with(change))
                        })
                        .cloned(),
                );
                for change in changed.iter().filter(|change| change.starts_with(path)) {
                    for ancestor in change
                        .ancestors()
                        .take_while(|ancestor| ancestor.starts_with(path))
                    {
                        self.add_nested(ancestor, project.project_id, &mut roots);
                    }
                    if change.is_dir() && !roots.iter().any(|root| change.starts_with(&root.path)) {
                        self.nested(change, path, project.project_id, &mut roots);
                    }
                }
            }
        }
        let mut seen = HashSet::new();
        roots.retain(|root| seen.insert(root.path.clone()));
        roots.sort_by(|left, right| {
            (left.project, left.rank, &left.path).cmp(&(right.project, right.rank, &right.path))
        });
        roots
    }

    fn at(&self, base: &Path, project: Option<ProjectId>, out: &mut Vec<Root>) {
        let locations = if project.is_some() {
            &self.roots
        } else {
            &self.home
        };
        for (rank, location) in locations.iter().enumerate() {
            out.push(Root {
                place: None,
                path: base.join(location.suffix),
                project,
                provider: location.provider.clone(),
                rank,
                depth: location.depth,
            });
        }
    }

    fn nested(&self, start: &Path, project: &Path, id: ProjectId, out: &mut Vec<Root>) {
        for item in WalkDir::new(start)
            .follow_root_links(false)
            .into_iter()
            .filter_entry(|item| {
                item.file_type().is_dir()
                    && item.file_name() != ".git"
                    && !is_temporary(item.path())
                    && !self.roots.iter().any(|root| {
                        item.path()
                            .parent()
                            .is_some_and(|path| path.ends_with(root.suffix))
                    })
            })
        {
            match item {
                Ok(dir) if dir.path() != project => self.add_nested(dir.path(), id, out),
                Ok(_) => {}
                Err(error) => tracing::warn!(%error,"Cannot look for nested skill roots"),
            }
        }
    }

    fn add_nested(&self, path: &Path, id: ProjectId, out: &mut Vec<Root>) {
        for (rank, location) in self.roots.iter().enumerate() {
            if location.provider.is_some() && path.ends_with(location.suffix) && path.is_dir() {
                out.push(Root {
                    place: None,
                    path: path.to_owned(),
                    project: Some(id),
                    provider: location.provider.clone(),
                    rank,
                    depth: location.depth,
                });
            }
        }
    }
}

/// Finds visible skill folders to the depth the provider searches, without following links.
pub(super) fn folders(root: &mut Root) -> Result<Vec<PathBuf>, HandlerError> {
    let mut folders = Vec::new();
    if !root.path.try_exists().map_err(internal)? {
        return Ok(folders);
    }
    let real = real_path(&root.path).map_err(internal)?;
    if real != root.path && root.project.is_some() {
        return Ok(folders);
    }
    // Keep the same spelling as the enumerated children when a later provider report
    // reuses the inventory without walking a symlinked home folder again.
    root.path = real;
    for child in WalkDir::new(&root.path)
        .min_depth(1)
        .max_depth(root.depth)
        .follow_root_links(false)
        .into_iter()
        .filter_entry(|child| {
            child.file_type().is_dir()
                && !is_temporary(child.path())
                && (root.depth == 1 || !child.file_name().as_encoded_bytes().starts_with(b"."))
        })
    {
        let child = match child {
            Ok(child) => child,
            Err(error) => {
                tracing::warn!(%error, "Cannot look for a skill folder");
                continue;
            }
        };
        let folder = child.into_path();
        match fs::symlink_metadata(folder.join(ENTRY)) {
            Ok(metadata) if metadata.is_file() || metadata.is_symlink() => folders.push(folder),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(internal(error)),
        }
    }
    folders.sort();
    Ok(folders)
}

/// Personal settings folders of the currently selected accounts.
pub(super) type AccountHomes =
    HashMap<ProviderId, sidekicks_contracts::provider::account::record::ProviderAccountId>;
