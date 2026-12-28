//! Passive registry watches exist only for the lifetime of their distribution connection.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::project::ProjectId;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl::{WslStream, running_distributions};
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_workspace::wsl::distribution_place;
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;

use super::refusal::internal;
use super::roots::{AccountHomes, Locations, Root};
use super::visibility::account_file;
use super::{Refresh, SkillLibrary};
use crate::definition::watch::{RegistryFileWatch, RegistryNotice, RegistryRoot};
use crate::plugin::PluginRoot;
use crate::plugin::distribution::{Installations, Sources};
use crate::wsl;

pub(super) struct Guest {
    pub(super) home: PathBuf,
    pub(super) data: PathBuf,
    pub(super) mounted: PathBuf,
    plugins: Installations,
    watch: AbortOnDropHandle<()>,
    request: Watch,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Watch {
    projects: Vec<PathBuf>,
    accounts: AccountHomes,
    plugins: Vec<PathBuf>,
}

impl SkillLibrary {
    /// A session or explicit project edit can start the distribution. Startup discovery cannot.
    pub(crate) async fn activate(&self, place: &WslPlace) -> Result<(), HandlerError> {
        let mut roots = self.roots.lock().await;
        if self
            .guests
            .lock()
            .await
            .get(place)
            .is_some_and(|guest| !guest.watch.is_finished())
            && running_distributions(&self.spawner)
                .borrow()
                .contains(place)
        {
            return Ok(());
        }
        wsl::activate(&self.spawner, place)
            .await
            .map_err(internal)?;
        self.follow(&mut roots, place, true).await
    }

    /// Activate the attached project's distribution, if any. Propagate lookup and startup errors.
    pub(crate) async fn project_place(
        &self,
        id: Option<ProjectId>,
    ) -> Result<Option<WslPlace>, HandlerError> {
        let Some(id) = id else { return Ok(None) };
        let projects = self
            .projects
            .read_attached_roots()
            .await
            .map_err(internal)?;
        let place = projects
            .iter()
            .find(|project| project.project_id == id)
            .and_then(|project| distribution_place(project.place.as_ref()))
            .cloned();
        if let Some(place) = &place {
            self.activate(place).await?;
        }
        Ok(place)
    }

    /// A snapshot of the login homes for distributions in the registry.
    pub(crate) async fn guest_homes(&self) -> Vec<(WslPlace, PathBuf)> {
        self.guests
            .lock()
            .await
            .iter()
            .map(|(place, guest)| (place.clone(), guest.home.clone()))
            .collect()
    }

    /// Installation records and relative paths never cross distributions.
    pub(crate) async fn plugin_roots(&self, place: Option<&WslPlace>) -> Vec<PluginRoot> {
        match place {
            Some(place) => self
                .guests
                .lock()
                .await
                .get(place)
                .map_or_default(|guest| guest.plugins.roots()),
            None => self.plugins.roots().as_ref().clone(),
        }
    }

    pub(super) async fn refresh_installations(
        &self,
        place: &WslPlace,
        paths: &[PathBuf],
    ) -> Result<bool, HandlerError> {
        let _roots = self.roots.lock().await;
        {
            let guests = self.guests.lock().await;
            let Some(guest) = guests.get(place) else {
                return Ok(false);
            };
            if !paths.is_empty() && !plugin_event(&guest.request.plugins, paths) {
                return Ok(false);
            }
        }
        let (sources, folders) = self.guest_plugins(place).await?;
        let mut plugins = {
            let guests = self.guests.lock().await;
            let Some(guest) = guests.get(place) else {
                return Ok(false);
            };
            if guest.request.plugins != folders {
                let mut request = guest.request.clone();
                drop(guests);
                request.plugins = folders;
                self.arm_guest(place, request, sources).await?;
                return Ok(true);
            }
            guest.plugins.clone()
        };
        if !self.read_installations(sources, &mut plugins).await {
            return Ok(false);
        }
        if let Some(guest) = self.guests.lock().await.get_mut(place) {
            guest.plugins = plugins;
        }
        Ok(true)
    }

    pub(super) async fn follow_guests(&self, active: &[WslPlace], roots_changed: bool) {
        let mut roots = self.roots.lock().await;
        let mut guests = self.guests.lock().await;
        let previous = guests.len();
        guests.retain(|place, _| active.contains(place));
        let removed = guests.len() != previous;
        drop(guests);
        if removed {
            self.retain_guests(&mut roots, active);
        }
        for place in active {
            if !roots_changed
                && self
                    .guests
                    .lock()
                    .await
                    .get(place)
                    .is_some_and(|guest| !guest.watch.is_finished())
            {
                continue;
            }
            // Project or account changes already queue one registry refresh for all disks.
            if let Err(error) = self.follow(&mut roots, place, !roots_changed).await {
                tracing::warn!(%error, distro=place.distro.as_str(), "Cannot follow this registry");
            }
        }
    }

    async fn follow(
        &self,
        roots: &mut Vec<Root>,
        place: &WslPlace,
        refresh_agents: bool,
    ) -> Result<(), HandlerError> {
        let (sources, paths) = self.guest_plugins(place).await?;
        let request = Watch {
            plugins: paths,
            projects: self
                .attached(Some(place))
                .await?
                .into_iter()
                .map(|project| project.canonical_root)
                .collect(),
            accounts: self.accounts().await?,
        };
        if self
            .guests
            .lock()
            .await
            .get(place)
            .is_some_and(|guest| !guest.watch.is_finished() && guest.request == request)
        {
            return Ok(());
        }
        self.arm_guest(place, request, sources).await?;
        let result = async {
            self.reload(roots, Some(place), Refresh::Files(Vec::new()))
                .await?;
            if refresh_agents
                && let Some(agents) = self.agents.get().and_then(std::sync::Weak::upgrade)
            {
                agents.refresh(Some(place), &[]).await?;
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            let mut guests = self.guests.lock().await;
            guests.remove(place);
            let active = guests.keys().cloned().collect::<Vec<_>>();
            drop(guests);
            self.retain_guests(roots, &active);
        }
        result
    }

    // Arm before reading. Equal inventory hashes in a different login folder
    // identify different files, so only reuse revisions for the same roots.
    async fn arm_guest(
        &self,
        place: &WslPlace,
        request: Watch,
        sources: Sources,
    ) -> Result<(), HandlerError> {
        let Some(mut stream) = wsl::observe(&self.spawner, place, &request)
            .await
            .map_err(internal)?
        else {
            return Err(internal("The distribution closed before discovery."));
        };
        let (home, data, mounted): (PathBuf, PathBuf, PathBuf) =
            stream.read_reply().await.map_err(internal)?;
        self.recover_writes(Some(place)).await?;
        let changes = self.changes.clone();
        let origin = place.clone();
        let watch = AbortOnDropHandle::new(tokio::spawn(async move {
            loop {
                match stream.read_reply::<Vec<PathBuf>>().await {
                    Ok(paths) => {
                        if changes.send((origin.clone(), paths)).await.is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        tracing::debug!(%error, distro=origin.distro.as_str(),"Registry feed ended");
                        break;
                    }
                }
            }
        }));
        let mut plugins = self
            .guests
            .lock()
            .await
            .get(place)
            .filter(|guest| guest.request.plugins == request.plugins)
            .map_or_default(|guest| guest.plugins.clone());
        self.read_installations(sources, &mut plugins).await;
        self.guests.lock().await.insert(
            place.clone(),
            Guest {
                home,
                data,
                mounted,
                plugins,
                watch,
                request,
            },
        );
        Ok(())
    }

    fn retain_guests(&self, roots: &mut Vec<Root>, active: &[WslPlace]) {
        let visible =
            |place: &Option<WslPlace>| place.as_ref().is_none_or(|place| active.contains(place));
        roots.retain(|root| visible(&root.place));
        self.visibility
            .write()
            .expect("the registry owns the settings snapshot")
            .retain_guests(active);
        let entries = self
            .list()
            .skills
            .iter()
            .filter(|row| visible(&row.place))
            .cloned()
            .collect();
        self.publish(entries);
        self.notify_definitions(None);
    }

    fn notify_definitions(&self, place: Option<WslPlace>) {
        if self.definitions.send((place, Vec::new())).is_err() {
            tracing::debug!("No saved agent registry is listening for file changes");
        }
    }
}

fn plugin_event(plugins: &[PathBuf], paths: &[PathBuf]) -> bool {
    paths.iter().any(|path| {
        plugins
            .iter()
            .any(|root| path.starts_with(root) || root.starts_with(path))
    })
}

pub(super) async fn start(
    locations: &Locations,
    home: &Path,
    data: &Path,
    providers: &[&ProviderDescriptor],
    homes: &AccountHomes,
    projects: Option<Vec<PathBuf>>,
    plugins: &[PathBuf],
) -> Result<(AbortOnDropHandle<()>, mpsc::Receiver<RegistryNotice>), HandlerError> {
    let mut roots = locations.home_watch(home, projects.is_none());
    roots.extend(plugins.iter().map(|path| RegistryRoot {
        path: path.clone(),
        is_created_when_missing: false,
    }));
    for descriptor in providers {
        if let Some(rules) = descriptor.skill_files
            && let Some(path) = account_file(data, None, homes, &descriptor.provider_id(), &rules)
        {
            roots.push(RegistryRoot {
                path,
                is_created_when_missing: false,
            });
        }
    }
    if let Some(projects) = projects {
        for path in projects {
            if tokio::fs::try_exists(&path).await.map_err(internal)? {
                roots.push(RegistryRoot {
                    path,
                    is_created_when_missing: false,
                });
            }
        }
    }
    RegistryFileWatch::route_roots(roots, false)
        .await
        .map_err(internal)
}

/// Report guest roots and changes while the registry watch is live.
/// Fail on invalid arguments, unavailable folders, watch failures or stream errors.
pub(crate) async fn serve(
    spawner: &Spawner,
    arguments: serde_json::Value,
    mut stream: WslStream,
    providers: &[&ProviderDescriptor],
) -> io::Result<()> {
    let Watch {
        projects,
        accounts,
        plugins,
    } = serde_json::from_value(arguments)?;
    let mut login = sidekicks_platforms::wsl::guest_environment(spawner)?.clone();
    let folders = sidekicks_platforms::wsl::guest_folders(spawner)?;
    let locations = Locations::new(providers, &folders.login);
    let (_router, mut changes) = start(
        &locations,
        &folders.login,
        &folders.data,
        providers,
        &accounts,
        Some(projects),
        &plugins,
    )
    .await
    .map_err(io::Error::other)?;
    stream
        .reply(&(&folders.login, &folders.data, &folders.mounted_data))
        .await?;
    loop {
        let notice = tokio::select! {
            notice = changes.recv() => match notice {
                Some(notice) => notice,
                None => return Ok(()),
            },
            true = login.changed() => RegistryNotice::Incomplete,
        };
        let paths = match notice {
            RegistryNotice::Changed(paths)
                if plugin_event(&plugins, &paths)
                    || locations.definitions_changed(&paths)
                    || paths.iter().any(|path| path.starts_with(&folders.data))
                    || locations.memory_changed(&paths)
                    || locations.relevant(&paths).await =>
            {
                paths
            }
            RegistryNotice::Changed(_) => continue,
            RegistryNotice::Incomplete => Vec::new(),
            RegistryNotice::Failed(failure) => return Err(io::Error::other(failure)),
        };
        stream.reply(&paths).await?;
    }
}
