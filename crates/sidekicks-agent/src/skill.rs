//! The machine's live skill library. A single publisher owns the order of file operations,
//! database records and refreshed lists, including changes made by another window.

use std::collections::HashMap;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::account::record::ProviderAccountNotification;
use sidekicks_contracts::skill::{SkillId, SkillListEntry, SkillListResponse};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::Spawner;
use sidekicks_provider::account::registry::publication::AccountUpdate;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::git::worktree::watch::{WatchHold, WatchTarget, WorkingFolderWatcher};
use sidekicks_workspace::project::records::{AttachedProjectRoot, ProjectRecords};
use tokio::sync::{Mutex, broadcast, watch as snapshots};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::definition::watch::{RegistryFileWatch, RegistryNotice, RegistryWatchError};
use crate::plugin::PluginLibrary;
use refusal::{internal, missing};
use roots::{AccountHomes, Locations, Root};

mod availability;
pub mod call_form;
pub(crate) mod folder;
mod name;
pub mod pack;
pub mod picks;
pub(crate) mod record;
pub mod refresh;
mod refusal;
pub(crate) mod registry;
mod roots;
pub(crate) mod save;
pub(crate) mod scan;
pub mod schema;
pub(crate) mod visibility;
pub(crate) mod watch;

pub use roots::OWN_ROOT;

#[derive(serde::Serialize, serde::Deserialize)]
enum Refresh {
    Files(Vec<PathBuf>),
    Reload,
    Plugins,
    Reports,
}

impl Refresh {
    fn paths(&self) -> Option<&[PathBuf]> {
        match self {
            Self::Files(paths) => Some(paths),
            Self::Reload => Some(&[]),
            Self::Plugins | Self::Reports => None,
        }
    }
}

/// The daemon's services and notifications used by the file library.
pub struct SkillLibraryStart {
    /// Distribution connections for registries on other disks.
    pub spawner: Spawner,
    /// The distribution command overrides for plugin reads.
    pub settings: Arc<dyn sidekicks_workspace::machine_settings::MachineSettingsReader>,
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
    pub attachments: snapshots::Receiver<()>,
    /// Changes to the selected account.
    pub accounts: broadcast::Receiver<AccountUpdate>,
    /// Stops file watching and releases every hold.
    pub stop: CancellationToken,
}

/// The snapshot used by the skills screen, queue admission and session packs.
pub struct SkillLibrary {
    pub(crate) spawner: Spawner,
    pub(crate) settings: Arc<dyn sidekicks_workspace::machine_settings::MachineSettingsReader>,
    pub(crate) agents:
        std::sync::OnceLock<std::sync::Weak<crate::definition::registry::DefinitionRegistry>>,
    descriptors: crate::wsl::Descriptors,
    guests: Mutex<HashMap<WslPlace, watch::Guest>>,
    changes: tokio::sync::mpsc::Sender<(WslPlace, Vec<PathBuf>)>,
    home: PathBuf,
    plugins: Arc<PluginLibrary>,
    projects: Arc<ProjectRecords>,
    providers: Arc<ProviderRegistry>,
    reads: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    locations: Locations,
    roots: Mutex<Vec<Root>>,
    visibility: RwLock<visibility::Visibility>,
    definitions: broadcast::Sender<(Option<WslPlace>, Vec<PathBuf>)>,
    listed: snapshots::Sender<Arc<SkillListResponse>>,
}

impl SkillLibrary {
    /// Restores interrupted writes and starts discovery before the daemon accepts an edit.
    pub async fn start(start: SkillLibraryStart) -> Result<Arc<Self>, HandlerError> {
        let SkillLibraryStart {
            spawner,
            settings,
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
        let descriptors = providers
            .drivers()
            .map(|(id, _)| providers.descriptor(id))
            .collect::<Result<Vec<_>, _>>()?;
        let locations = Locations::new(&descriptors, &home);
        let mut running = sidekicks_platforms::wsl::running_distributions(&spawner);
        let (changes, mut guest_changes) = tokio::sync::mpsc::channel(32);
        let mut project_changes = folders.changed_paths(locations.project_paths());
        let mut plugin_changes = plugins.watch();
        let mut health = projects.folder_health().on_folder_change();
        let library = Arc::new(Self {
            spawner,
            settings,
            agents: std::sync::OnceLock::new(),
            descriptors,
            changes,
            guests: Mutex::default(),
            home,
            plugins,
            projects,
            providers,
            reads,
            writer,
            locations,
            roots: Mutex::default(),
            visibility: RwLock::default(),
            definitions: broadcast::channel(32).0,
            listed: snapshots::channel(Arc::new(SkillListResponse { skills: vec![] })).0,
        });
        let mut homes = library.accounts().await?;
        let (mut routing, mut home_changes) = library.home_watch(&homes).await?;
        library.recover_writes(None).await?;
        let mut holds = HashMap::new();
        library.hold_projects(&folders, &mut holds).await?;
        {
            let mut roots = library.roots.lock().await;
            library
                .reload(&mut roots, None, Refresh::Files(Vec::new()))
                .await?;
        }
        let places = running.borrow_and_update().clone();
        library.follow_guests(&places, false).await;
        let weak = Arc::downgrade(&library);
        tokio::spawn(async move {
            loop {
                let mut distribution = None;
                let mut projects_changed = false;
                let mut accounts_changed = false;
                let mut home_changed = false;
                let mut plugins_changed = false;
                let mut paths = tokio::select! {
                    biased;
                    () = stop.cancelled() => break,
                    result = running.changed() => {
                        if result.is_err() {break;}
                        let Some(library) = weak.upgrade() else { break };
                        let places = running.borrow_and_update().clone();
                        library.follow_guests(&places, false).await;
                        continue;
                    }
                    Some((place,paths)) = guest_changes.recv() => {
                        distribution = Some(place);
                        paths
                    }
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
                    result = accounts.recv() => match result.map(AccountUpdate::into_notification) {
                        Ok(Some(ProviderAccountNotification::AccountChanged {..}
                            | ProviderAccountNotification::AccountRemoved {..}) | None)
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
                            tracing::error!(
                                error = &error as &(dyn Error + 'static),
                                "The skill folder watch stopped"
                            );
                            continue;
                        }
                    },
                    result = project_changes.recv() => match result {
                        Ok(paths) if paths.iter().all(|path| path.is_absolute()) => paths.to_vec(),
                        Ok(_) => continue,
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
                            tracing::error!(
                                error = &error as &(dyn Error + 'static),
                                "Cannot find the selected provider accounts"
                            );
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
                            tracing::error!(
                                error = &error as &(dyn Error + 'static),
                                "Cannot watch skill settings for the selected account"
                            );
                        }
                    }
                }
                if projects_changed
                    && let Err(error) = library.hold_projects(&folders, &mut holds).await
                {
                    tracing::error!(
                        error = &error as &(dyn Error + 'static),
                        "Could not follow new project skill folders"
                    );
                }
                if projects_changed || accounts_changed {
                    let places = running.borrow().clone();
                    library.follow_guests(&places, true).await;
                }
                if let Some(place) = &distribution {
                    match library.refresh_installations(place, &paths).await {
                        Ok(true) => {
                            paths.clear();
                            plugins_changed = true;
                        }
                        Ok(false) => {}
                        Err(error) => {
                            tracing::warn!(
                                error = &error as &(dyn Error + 'static),
                                "Cannot read the distribution's plugin settings"
                            )
                        }
                    }
                }
                if library.locations.definitions_changed(&paths)
                    && library
                        .definitions
                        .send((distribution.clone(), paths.clone()))
                        .is_err()
                {
                    tracing::debug!("No saved agent registry is listening for file changes");
                }
                let memory_changed = library.locations.memory_changed(&paths);
                let mut roots = library.roots.lock().await;
                if distribution.is_none()
                    && !home_changed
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
                // A guest sends one batch for all roots. A replaced account watch can also
                // lose queued edits, so both use the empty batch to reconcile their files.
                let refresh = if plugins_changed && distribution.is_none() {
                    Refresh::Plugins
                } else {
                    Refresh::Files(paths)
                };
                if let Err(error) = library
                    .reload(&mut roots, distribution.as_ref(), refresh)
                    .await
                {
                    tracing::error!(
                        error = &error as &(dyn Error + 'static),
                        "Could not refresh the skill library"
                    );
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
        watch::start(
            &self.locations,
            &self.home,
            &sidekicks_store::data_folder::data_folder(&self.home),
            &self.descriptors,
            homes,
            None,
            &[],
        )
        .await
    }

    async fn watch_files(
        mut roots: Vec<crate::definition::watch::RegistryRoot>,
    ) -> Result<
        (
            AbortOnDropHandle<()>,
            tokio::sync::mpsc::Receiver<RegistryNotice>,
        ),
        HandlerError,
    > {
        let mut watch = RegistryFileWatch::default();
        let changes = loop {
            match watch.register(roots.clone()).await {
                Ok(changes) => break changes,
                Err(RegistryWatchError::Root { root, failure }) if roots.len() > 1 => {
                    tracing::error!(
                        error = &failure as &(dyn Error + 'static),
                        path = %root.display(),
                        "Cannot watch this registry root"
                    );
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
    pub fn watch(&self) -> snapshots::Receiver<Arc<SkillListResponse>> {
        self.listed.subscribe()
    }

    /// Paths touched in saved agent roots. A lag or an empty batch calls for a full read.
    pub(crate) fn observe_definitions(
        &self,
    ) -> broadcast::Receiver<(Option<WslPlace>, Vec<PathBuf>)> {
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

    /// An explicit reload scans every file. Inventory notices reuse the watched files.
    async fn refresh(&self, read_files: bool) -> Result<(), HandlerError> {
        let refresh = || {
            if read_files {
                Refresh::Reload
            } else {
                Refresh::Reports
            }
        };
        let mut roots = self.roots.lock().await;
        let guests = self.guest_homes().await;
        let mut failure = None;
        for place in std::iter::once(None).chain(guests.iter().map(|(place, _)| Some(place))) {
            if let Err(error) = self.reload(&mut roots, place, refresh()).await {
                tracing::error!(
                    error = &error as &(dyn Error + 'static),
                    ?place,
                    "Could not refresh every registry source"
                );
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn entry(&self, id: SkillId) -> Result<SkillListEntry, HandlerError> {
        self.list()
            .skills
            .iter()
            .find(|entry| entry.skill_id == id)
            .cloned()
            .ok_or_else(missing)
    }

    async fn attached(
        &self,
        place: Option<&WslPlace>,
    ) -> Result<Vec<AttachedProjectRoot>, HandlerError> {
        let mut projects = self
            .projects
            .read_attached_roots()
            .await
            .map_err(internal)?;
        projects.retain(|project| {
            sidekicks_workspace::wsl::distribution_place(project.place.as_ref()) == place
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
        let projects = self.attached(None).await?;
        holds.retain(|path, hold| {
            projects.iter().any(|project| {
                project.canonical_root == *path && hold.belongs_to(project.repo_mount_id)
            })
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
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        path = %folder.display(),
                        "Cannot watch this project's skills"
                    );
                }
            }
        }
        Ok(())
    }

    fn folder(entry: &SkillListEntry) -> &Path {
        Path::new(entry.folder_path.as_str())
    }
}
