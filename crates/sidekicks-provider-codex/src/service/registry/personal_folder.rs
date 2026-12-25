//! The reads on the person's own Codex folder: a read with no service of the daemon's there to run
//! on runs on a read's transient service on the folder, which holds the folder until it has
//! stopped, so at most one such service runs on the folder at a time, whatever it reads.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_platforms::{PathRules, distribution_of};
use sidekicks_provider::account::credential_home::is_managed_profile;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::wsl::{GuestTarget, prepare_home};
use tokio::task::JoinHandle;

use super::distribution::personal_folder;
use super::retire::retire_service;
use super::{CodexServiceRegistry, home_socket_path, is_terminal_reach_home};
use crate::DESCRIPTOR;
use crate::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::service::supervisor::CodexService;
use crate::service::trust::terminal_restart_owed;
use crate::session::errors::CodexError;

pub(crate) mod read;
pub(crate) mod stored_turns;

/// Selects the command for a terminal service without rereading settings during a check.
pub(crate) enum TerminalCommand {
    /// Apply the currently stored command.
    Stored,
    /// Use the checked override, or the provider's default when absent.
    Checked(Option<String>),
}

impl CodexServiceRegistry {
    /// Every distribution's terminal service and the native one, including any reconnecting.
    pub(crate) fn terminal_services(&self) -> Vec<Arc<CodexService>> {
        self.lock()
            .by_home
            .values()
            .filter(|service| {
                is_terminal_reach_home(service.home()) && !service.is_retiring_terminal()
            })
            .cloned()
            .collect()
    }

    fn terminal_home_service(&self, place: Option<&WslPlace>) -> Option<Arc<CodexService>> {
        self.lock()
            .by_home
            .values()
            .find(|service| {
                is_terminal_reach_home(service.home())
                    && service
                        .dependencies()
                        .guest
                        .as_ref()
                        .map(|guest| &guest.place)
                        == place
            })
            .cloned()
    }

    /// The switch is on only while the service is up or returning after a disconnect.
    pub(crate) fn terminal_reach_service(
        &self,
        place: Option<&WslPlace>,
    ) -> Option<Arc<CodexService>> {
        self.terminal_home_service(place)
            .filter(|service| service.is_serving() && !service.is_retiring_terminal())
    }

    /// Applies a switch to the person's folder in one place. A stopped guest needs no launch.
    pub(crate) async fn set_terminal_reach(
        &self,
        place: Option<Place>,
        command: TerminalCommand,
        enabled: bool,
    ) -> Result<(), DriverError> {
        let distribution = match place {
            Some(Place::Wsl(place)) => Some(place),
            _ => None,
        };
        let _hold = self.terminal_changes.acquire(distribution.clone()).await;
        if !enabled {
            let joined = if distribution.is_none()
                && self.terminal_home_service(None).is_none()
                && self
                    .retiring_terminal(&self.homes.terminal_reach_home())
                    .is_none()
            {
                self.join_kept_terminal_service().await
            } else {
                Ok(())
            };
            drop(self.stop_terminal_service(distribution.as_ref()));
            return joined;
        }

        let (home, socket, dependencies, native_default) = if let Some(place) = &distribution {
            let target = match &command {
                TerminalCommand::Checked(_) => GuestTarget::Running(place),
                TerminalCommand::Stored => GuestTarget::Current(place),
            };
            let mut guest = prepare_home(&self.dependencies.spawner, target, &DESCRIPTOR, None)
                .await
                .map_err(internal)?;
            guest.command = match command {
                TerminalCommand::Checked(checked) => checked,
                TerminalCommand::Stored => {
                    self.dependencies
                        .command_search
                        .override_for(&DESCRIPTOR.provider_id(), Some(&Place::Wsl(place.clone())))
                        .await?
                }
            };
            let folder = personal_folder(&guest);
            // The socket and lock are both derived with the host path parser.
            if folder.to_str() != Some(PathRules::NATIVE.posix_form(&folder).as_str()) {
                return Err(internal(io::Error::other(
                    "The distribution's CODEX_HOME cannot be used for a terminal socket.",
                )));
            }
            self.ensure_personal_folder(&guest, &folder).await?;
            let socket = PathBuf::from(PathRules::NATIVE.posix_form(&home_socket_path(&folder)));
            let home = CodexServiceHome {
                codex_home: guest.host_path(&folder),
                kind: CodexHomeKind::PersonalFolder,
            };
            let dependencies = self.distribution_dependencies(Arc::new(guest), folder, None);
            (home, socket, dependencies, None)
        } else {
            let (home, make_default) = self.homes.terminal_folder();
            check_personal_folder(&self.dependencies.data_folder, &home.codex_home)
                .await
                .map_err(internal)?;
            let socket = home_socket_path(&home.codex_home);
            let mut dependencies = (*self.dependencies).clone();
            dependencies.personal_home.clone_from(&home.codex_home);
            (home, socket, Arc::new(dependencies), Some(make_default))
        };
        let selected = dependencies.guest.as_ref();
        if let Some(previous) = self.terminal_home_service(distribution.as_ref()) {
            if previous.home() == &home {
                let may_start = previous.may_start_for(selected)?;
                if previous.is_serving() && !previous.is_retiring_terminal() {
                    return Ok(());
                }
                if !may_start {
                    previous
                        .join_start(self.dependencies.startup_timeout)
                        .await?;
                    return Ok(());
                }
            }
            drop(self.stop_terminal_service(distribution.as_ref()));
        }
        if let Some(held) = self.retiring_terminal(&home) {
            let may_start = held.may_start_for(selected)?;
            if held.is_serving() {
                return self.reclaim_terminal(held, may_start).await;
            }
            // A previous shutdown can still own a pin after a failed stop.
            // Retry that supervisor before admitting a second one to the same home.
            retire_service(&self.services, &held).await?;
        }
        // Only Codex's default folder may be created. An override must already exist.
        if let Some(make_default) = native_default {
            if make_default {
                tokio::fs::create_dir_all(&home.codex_home)
                    .await
                    .map_err(internal)?;
            } else if !tokio::fs::metadata(&home.codex_home)
                .await
                .map_err(internal)?
                .is_dir()
            {
                return Err(internal(io::ErrorKind::NotADirectory.into()));
            }
        }
        let service = self.register_home(home, None, socket, Arc::clone(&dependencies))?;
        if !is_terminal_reach_home(service.home()) {
            return Err(internal(io::Error::other(
                "An account is using the terminal folder.",
            )));
        }
        if !service.may_start_for(selected)? {
            service
                .join_start(self.dependencies.startup_timeout)
                .await?;
            return Ok(());
        }
        let Err(error) = service
            .ensure_started(self.dependencies.startup_timeout)
            .await
        else {
            return Ok(());
        };
        let removed = {
            let mut services = self.lock();
            let key = &service.home().codex_home;
            if services
                .by_home
                .get(key)
                .is_some_and(|current| Arc::ptr_eq(current, &service))
            {
                // A join can finish just after this caller's deadline, while another
                // client is working on the retained terminal. Wait for its last user.
                let removed = services.by_home.remove(key);
                services.replaced.push(Arc::clone(&service));
                removed
            } else {
                None
            }
        };
        if let Some(removed) = removed {
            drop(self.retire_once_free(removed));
        }
        Err(error.into())
    }

    fn retiring_terminal(&self, home: &CodexServiceHome) -> Option<Arc<CodexService>> {
        let services = self.lock();
        services
            .replaced
            .iter()
            .find(|service| service.home() == home && service.is_retiring_terminal())
            .cloned()
    }

    // A rapid retry or off/on must not pin the same terminal in two supervisors. Keep the
    // existing retirement armed until this very connection verifies or promises a safe move.
    async fn reclaim_terminal(
        &self,
        service: Arc<CodexService>,
        may_start: bool,
    ) -> Result<(), DriverError> {
        let bound = self.dependencies.startup_timeout;
        if may_start {
            service.ensure_started(bound).await?;
        } else {
            service.join_start(bound).await?;
        }
        let restart = may_start
            && service.kind() == CodexServiceKind::Terminal
            && terminal_restart_owed(&service, &*service.connection()?).await?;
        {
            let mut services = self.lock();
            if services.is_shutting_down {
                return Err(internal(io::Error::other("The service is shutting down.")));
            }
            service.resume_terminal();
            services.replaced.retain(|old| !Arc::ptr_eq(old, &service));
            services
                .by_home
                .insert(service.home().codex_home.clone(), Arc::clone(&service));
        }
        if restart {
            service.request_planned_restart();
        }
        Ok(())
    }

    /// Waits for a non-movable terminal socket outside the switch lock. Fails if this
    /// service lost its place or the last user's departure cannot be verified.
    pub(super) async fn begin_terminal_replacement(
        &self,
        service: &Arc<CodexService>,
        beside: bool,
    ) -> Result<sidekicks_std::keyed_lock::KeyHold<'_, Option<WslPlace>>, CodexError> {
        let place = service
            .dependencies()
            .guest
            .as_ref()
            .map(|guest| guest.place.clone());
        loop {
            if !beside {
                service.when_free_to_stop().await?;
            }
            let hold = self.terminal_changes.acquire(place.clone()).await;
            if service.is_retiring_terminal()
                || !self
                    .home_service(&service.home().codex_home)
                    .is_some_and(|current| Arc::ptr_eq(&current, service))
            {
                return Err(CodexError::Transport {
                    detail: "The terminal service changed before Codex could restart.".to_owned(),
                    cause: None,
                });
            }
            if beside || service.terminal_sessions().await?.is_empty() {
                return Ok(hold);
            }
        }
    }

    /// A late replacement on the home socket may already be serving a terminal client.
    pub(super) async fn discard_replacement(&self, service: Arc<CodexService>, beside: bool) {
        if beside {
            if service.retire().await.is_err() {
                // A later shutdown must still be able to retry the pinned stop.
                self.lock().replaced.push(service);
            }
        } else {
            self.lock().replaced.push(Arc::clone(&service));
            drop(self.retire_once_free(service));
        }
    }

    /// Retires only this place's service when its last terminal and command leave it.
    pub(crate) fn stop_terminal_service(&self, place: Option<&WslPlace>) -> Option<JoinHandle<()>> {
        let service = self.terminal_home_service(place)?;
        self.leave_home(&service)
            .map(|service| self.retire_once_free(service))
    }
}

/// Prevents a personal command or join from using an app account.
/// Fails if the folder cannot be checked on the provider's file system.
pub(super) async fn check_personal_folder(data: &Path, folder: &Path) -> io::Result<()> {
    if !folder.is_absolute() {
        return Err(io::Error::other("Choose an absolute path for CODEX_HOME."));
    }
    if PathRules::NATIVE == PathRules::Windows && distribution_of(folder).is_some() {
        return Err(io::Error::other(
            "Choose a Windows folder for CODEX_HOME on Windows.",
        ));
    }
    if is_managed_profile(data, folder).await? {
        return Err(io::Error::other("CODEX_HOME points to an app account."));
    }
    Ok(())
}

pub(super) fn internal(error: io::Error) -> DriverError {
    DriverError::Internal(Box::new(error))
}
