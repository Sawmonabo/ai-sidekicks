//! The machine's live skill library. A single publisher owns the order of file operations,
//! database records and refreshed lists, including changes made by another window.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountNotification;
use sidekicks_contracts::skill::{SkillId, SkillListEntry, SkillListResponse};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::git::worktree::watch::{WatchHold, WatchTarget, WorkingFolderWatcher};
use sidekicks_workspace::project::records::{AttachedProjectRoot, ProjectRecords};
use tokio::sync::{Mutex, broadcast, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::definition::watch::{RegistryFileWatch, RegistryNotice, RegistryWatchError};
use crate::plugin::PluginLibrary;
use refusal::{internal, missing};
use roots::{AccountHomes, Locations, Root};

mod availability;
pub mod call_form;
mod folder;
mod name;
pub mod pack;
pub mod picks;
mod record;
pub mod refresh;
mod refusal;
mod registry;
mod roots;
mod save;
mod scan;
pub mod schema;

enum Refresh {
    Files(Vec<PathBuf>),
    Plugins,
    Provider,
}

/// The daemon's services and notifications used by the file library.
pub struct SkillLibraryStart {
    /// The person's home folder.
    pub home: PathBuf,
    /// Plugin installations supplying read-only skills and agents.
    pub plugins: Arc<PluginLibrary>,
    /// Registered provider drivers.
    pub providers: Arc<ProviderRegistry>,
    /// Database reads for the records and account homes.
    pub reads: Arc<DatabaseReadPool>,
    /// The records' single writer.
    pub writer: Arc<DatabaseWriter>,
    /// Current project roots.
    pub projects: Arc<ProjectRecords>,
    /// The existing shared tree watches.
    pub folders: Arc<WorkingFolderWatcher>,
    /// Changes to the set of attached projects.
    pub attachments: watch::Receiver<()>,
    /// Changes to the selected account.
    pub accounts: broadcast::Receiver<ProviderAccountNotification>,
    /// Stops file watching and releases every hold.
    pub stop: CancellationToken,
}

/// The snapshot used by the skills screen, queue admission and session packs.
pub struct SkillLibrary {
    home: PathBuf,
    plugins: Arc<PluginLibrary>,
    projects: Arc<ProjectRecords>,
    providers: Arc<ProviderRegistry>,
    reads: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    locations: Locations,
    roots: Mutex<Vec<Root>>,
    definitions: broadcast::Sender<Vec<PathBuf>>,
    listed: watch::Sender<Arc<SkillListResponse>>,
}

impl SkillLibrary {
    /// Restores interrupted writes and starts discovery before the daemon accepts an edit.
    pub async fn start(start: SkillLibraryStart) -> Result<Arc<Self>, HandlerError> {
        let SkillLibraryStart {
            home,
            plugins,
            providers,
            reads,
            writer,
            projects,
            folders,
            mut attachments,
            mut accounts,
            stop,
        } = start;
        let locations = Locations::new(&providers, &home)?;
        let mut project_changes = folders.changed_paths(locations.project_paths());
        let mut plugin_changes = plugins.watch();
        let mut health = projects.folder_health().on_folder_change();
        let library = Arc::new(Self {
            home,
            plugins,
            projects,
            providers,
            reads,
            writer,
            locations,
            roots: Mutex::default(),
            definitions: broadcast::channel(32).0,
            listed: watch::channel(Arc::new(SkillListResponse { skills: vec![] })).0,
        });
        let mut homes = library.accounts().await?;
        let (mut routing, mut home_changes) = library.home_watch(&homes).await?;
        library.recover_writes().await?;
        let mut holds = HashMap::new();
        library.hold_projects(&folders, &mut holds).await?;
        {
            let mut roots = library.roots.lock().await;
            library
                .reload(&mut roots, Refresh::Files(Vec::new()))
                .await?;
        }
        let weak = Arc::downgrade(&library);
        tokio::spawn(async move {
            loop {
                let mut projects_changed = false;
                let mut accounts_changed = false;
                let mut home_changed = false;
                let mut plugins_changed = false;
                let paths = tokio::select! {
                    biased;
                    () = stop.cancelled() => break,
                    result = attachments.changed() => {
                        if result.is_err() { break; }
                        projects_changed = true; Vec::new()
                    }
                    result = health.recv() => {
                        if matches!(result,Err(broadcast::error::RecvError::Closed)) { break; }
                        projects_changed = true; Vec::new()
                    }
                    result = plugin_changes.changed() => {
                        if result.is_err() { break; }
                        plugins_changed = true;
                        Vec::new()
                    }
                    result = accounts.recv() => match result {
                        Ok(ProviderAccountNotification::AccountChanged {..} | ProviderAccountNotification::AccountRemoved {..})
                        | Err(broadcast::error::RecvError::Lagged(_)) => {
                            accounts_changed=true;
                            Vec::new()
                        },
                        Err(broadcast::error::RecvError::Closed) => break,
                        Ok(_) => continue,
                    },
                    Some(notice) = home_changes.recv() => match notice {
                        RegistryNotice::Changed(paths) => {
                            home_changed=true;
                            paths
                        },
                        RegistryNotice::Incomplete => {
                            tracing::warn!("Incomplete home watch, rereading skill folders");
                            Vec::new()
                        }
                        RegistryNotice::Failed(error) => {
                            tracing::error!(%error,"The skill folder watch stopped");
                            continue;
                        }
                    },
                    result = project_changes.recv() => match result {
                        Ok(paths) => paths.to_vec(),
                        Err(broadcast::error::RecvError::Lagged(_)) => Vec::new(),
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                };
                let Some(library) = weak.upgrade() else {
                    break;
                };
                if accounts_changed {
                    let current = match library.accounts().await {
                        Ok(current) if homes == current => continue,
                        Ok(current) => current,
                        Err(error) => {
                            tracing::error!(%error, "Cannot find the selected provider accounts");
                            continue;
                        }
                    };
                    match library.home_watch(&current).await {
                        Ok((next, changes)) => {
                            homes = current;
                            drop(std::mem::replace(&mut routing, next));
                            home_changes = changes;
                        }
                        Err(error) => {
                            tracing::error!(%error,"Cannot watch skill settings for the selected account");
                        }
                    }
                }
                if projects_changed
                    && let Err(error) = library.hold_projects(&folders, &mut holds).await
                {
                    tracing::error!(%error, "Could not follow new project skill folders");
                }
                if library.locations.definitions_changed(&paths)
                    && library.definitions.send(paths.clone()).is_err()
                {
                    tracing::debug!("No saved agent registry is listening for file changes");
                }
                let memory_changed = library.locations.memory_changed(&paths);
                let mut roots = library.roots.lock().await;
                if !home_changed
                    && !paths.is_empty()
                    && !paths
                        .iter()
                        .any(|path| roots.iter().any(|root| root.path.starts_with(path)))
                    && !library.locations.relevant(&paths).await
                {
                    if memory_changed {
                        library.refresh_packs();
                    }
                    continue;
                }
                let before = library.list();
                let refresh = if plugins_changed {
                    Refresh::Plugins
                } else if accounts_changed {
                    Refresh::Provider
                } else {
                    Refresh::Files(paths)
                };
                if let Err(error) = library.reload(&mut roots, refresh).await {
                    tracing::error!(%error, "Could not refresh the skill library");
                } else if (plugins_changed || memory_changed)
                    && Arc::ptr_eq(&before, &library.list())
                {
                    library.refresh_packs();
                }
            }
        });
        Ok(library)
    }

    async fn home_watch(
        &self,
        homes: &AccountHomes,
    ) -> Result<
        (
            AbortOnDropHandle<()>,
            tokio::sync::mpsc::Receiver<RegistryNotice>,
        ),
        HandlerError,
    > {
        let mut roots = self.locations.home_watch(&self.home);
        for (provider, folder) in homes {
            if let Some(rules) = self.providers.descriptor(provider)?.skill_files
                && let Some(name) = rules
                    .settings
                    .first()
                    .and_then(|setting| Path::new(setting).file_name())
                && tokio::fs::try_exists(folder).await.map_err(internal)?
            {
                roots.push(crate::definition::watch::RegistryRoot {
                    path: folder.join(name),
                    is_created_when_missing: false,
                });
            }
        }
        let mut watch = RegistryFileWatch::default();
        let changes = loop {
            match watch.register(roots.clone()).await {
                Ok(changes) => break changes,
                Err(RegistryWatchError::Root { root, failure }) if roots.len() > 1 => {
                    tracing::error!(%failure, path=%root.display(), "Cannot watch this registry root");
                    roots.retain(|entry| entry.path != root);
                }
                Err(error) => return Err(internal(error)),
            }
        };
        let routing = AbortOnDropHandle::new(tokio::spawn(async move {
            while watch.route_next_notice().await {}
        }));
        Ok((routing, changes))
    }

    /// The last whole list, including any folders reported missing.
    pub fn list(&self) -> Arc<SkillListResponse> {
        Arc::clone(&self.listed.borrow())
    }

    /// One live list. A slow reader sees the most recent whole snapshot.
    pub fn watch(&self) -> watch::Receiver<Arc<SkillListResponse>> {
        self.listed.subscribe()
    }

    /// Paths touched in saved agent roots. A lag or an empty batch calls for a full read.
    pub fn observe_definitions(&self) -> broadcast::Receiver<Vec<PathBuf>> {
        self.definitions.subscribe()
    }

    /// Rebuilds session packs after the saved agents changed without a skill edit.
    pub fn refresh_packs(&self) {
        self.listed.send_modify(|_| ());
    }

    /// The home containing personal registry roots.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The attached roots shared with the saved agent registry.
    pub fn projects(&self) -> &Arc<ProjectRecords> {
        &self.projects
    }

    /// Installs supplying read-only definitions in the same snapshot.
    pub fn plugins(&self) -> &Arc<PluginLibrary> {
        &self.plugins
    }

    /// The drivers used to build both this list and the packs.
    pub fn providers(&self) -> &ProviderRegistry {
        &self.providers
    }

    /// Rereads provider evidence against the latest filesystem snapshot.
    pub async fn refresh(&self) -> Result<(), HandlerError> {
        let mut roots = self.roots.lock().await;
        self.reload(&mut roots, Refresh::Provider).await
    }

    fn entry(&self, id: SkillId) -> Result<SkillListEntry, HandlerError> {
        self.list()
            .skills
            .iter()
            .find(|entry| entry.skill_id == id)
            .cloned()
            .ok_or_else(missing)
    }

    async fn attached(&self) -> Result<Vec<AttachedProjectRoot>, HandlerError> {
        let mut projects = self
            .projects
            .read_attached_roots()
            .await
            .map_err(internal)?;
        projects.retain(|project| {
            project.place.is_none()
                && !self
                    .projects
                    .folder_health()
                    .is_folder_gone(project.repo_mount_id)
        });
        Ok(projects)
    }

    async fn hold_projects(
        &self,
        folders: &WorkingFolderWatcher,
        holds: &mut HashMap<PathBuf, WatchHold>,
    ) -> Result<(), HandlerError> {
        let projects = self.attached().await?;
        holds.retain(|path, _| {
            projects
                .iter()
                .any(|project| project.canonical_root == *path)
        });
        for project in projects {
            let folder = project.canonical_root;
            if holds.contains_key(&folder) {
                continue;
            }
            let target = WatchTarget {
                folder: folder.clone(),
                repo_mount_id: project.repo_mount_id,
                place: project.place,
                vcs_type: project.vcs_type,
            };
            match folders.hold(&target).await {
                Ok(hold) => {
                    holds.insert(folder, hold);
                }
                Err(error) => {
                    tracing::warn!(%error,path=%folder.display(),"Cannot watch this project's skills");
                }
            }
        }
        Ok(())
    }

    fn folder(entry: &SkillListEntry) -> &Path {
        Path::new(entry.folder_path.as_str())
    }
}
