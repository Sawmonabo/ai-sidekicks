//! The Codex services of one driver, one per credential home: a session on an account the app
//! manages shares that account's lasting service, which a daemon restart keeps running, the one
//! switching service runs as lastingly in a home of the daemon's own on tokens the daemon hands it,
//! and the person's own Codex folder holds the terminal service while terminal reach is on, which
//! no session of the app runs on. A service listens on the home's own control socket, which a
//! terminal's plain `codex` joins, except for a planned restart's or a build move's second
//! service, which takes a socket of its own beside it under a name no daemon start reuses, the
//! terminal home's socket then pointed at it. The capability read and each MCP sign-in run one
//! short-lived service of their own on a folder of the daemon's own, which the registry never
//! holds, and a read or an account act no session names, on an account's home with no lasting
//! service to run on or on the person's own folder with no fitting service there, runs a transient
//! one on a socket of its own beside the home's, which the registry holds only until it has
//! stopped; on an account's home every holder of the same kind shares that one.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use futures::future::{BoxFuture, join_all};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::{CAN_LINK_A_SOCKET, create_private_folder, read_socket_link};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::daemon_stop::DaemonStopIntent;
use sidekicks_provider::service_log::provider_service_log_file_of_key;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::mutex_lock::lock;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::DESCRIPTOR;
use crate::account::{CODEX_EPHEMERAL_CREDENTIAL_STORE, CODEX_FILE_CREDENTIAL_STORE};
use crate::service::home::{
    CodexConversationHome, CodexHomeKind, CodexServiceHome, CodexServiceKind,
};
use crate::service::record::{recorded_home_keys, service_record_folder};
use crate::service::registry::personal_folder::stored_turns::StoredTurnWaits;
use crate::service::registry::transient::SharedTransients;
use crate::service::socket_link::{is_listening, point_socket_link_at_service};
use crate::service::supervisor::own_record::mark_own_record_replaced;
use crate::service::supervisor::start::kept_records::read_running_kept_services;
use crate::service::supervisor::start::kept_records::stop::{
    KeptServicesStop, report_kept_service_unstopped, stop_kept_services,
};
#[cfg(test)]
use crate::service::supervisor::test_service::ScriptedCodexService;
use crate::service::supervisor::{CodexService, CodexServiceDependencies, CodexServiceSocket};
use crate::service::telemetry_switches::compose_command_telemetry_switches;
use crate::session::errors::CodexError;

pub(crate) mod account_home_read;
pub(crate) mod personal_folder;
pub(crate) mod terminal_sessions;
mod transient;

/// The folder under a Codex home that holds its control sockets.
const CODEX_CONTROL_SOCKET_FOLDER: &str = "app-server-control";

/// The home's own control socket's name in that folder.
const CODEX_HOME_SOCKET_NAME: &str = "app-server-control.sock";

/// The folder under the daemon's data folder the capability read's service runs in as its home,
/// made empty before each read and removed after it.
const CODEX_CAPABILITY_READ_FOLDER: &str = "codex-capability-read";

/// The folder under the daemon's data folder the switching service runs in as its home, apart
/// from every account home.
pub(crate) const CODEX_SWITCHING_HOME_FOLDER: &str = "codex-switching";

/// The folder under the daemon's data folder each MCP sign-in through Codex's own client makes
/// its own folder in, removed after the sign-in.
const CODEX_MCP_SIGN_IN_FOLDER: &str = "codex-sign-in";

/// Resolves which Codex home a session's account runs in, and the one home terminal reach runs on.
pub(crate) trait CodexHomeResolver: Send + Sync {
    /// The home of `provider_account_id`'s account, never a folder outside the account's home, of
    /// the API-key kind where the account signs in with a pasted key. Fails with
    /// `provider.account.notFound` or `provider.account.credentialHome.unavailable`, and as the
    /// accounts' read fails.
    fn codex_home_for<'call>(
        &'call self,
        provider_account_id: &'call ProviderAccountId,
    ) -> BoxFuture<'call, Result<CodexServiceHome, DriverError>>;

    /// The person's own Codex folder, the one home the terminal service runs on.
    fn terminal_reach_home(&self) -> CodexServiceHome;

    /// Whether the terminal start makes that folder where it is missing: only the default one
    /// under the person's home, which Codex makes itself; a folder `CODEX_HOME` names is Codex's.
    fn may_make_terminal_reach_home(&self) -> bool;
}

/// One service per credential home, made on first use and kept while the driver lives.
pub(crate) struct CodexServiceRegistry {
    homes: Arc<dyn CodexHomeResolver>,
    dependencies: Arc<CodexServiceDependencies>,
    // Shared with the tasks that retire a service the switch took off its home.
    services: Arc<Mutex<RegisteredServices>>,
    // The waits on stored turns in the person's own Codex folder, which its reads read.
    stored_turn_waits: Mutex<StoredTurnWaits>,
}

#[derive(Default)]
struct RegisteredServices {
    by_home: HashMap<PathBuf, Arc<CodexService>>,
    // Services that left their home and are ending, so a shutdown meanwhile stops them too: those a
    // planned restart took over from until they are retired, and the one the switch-off stops.
    replaced: Vec<Arc<CodexService>>,
    // Services held by the reads and account acts no session names, on an account's home or the
    // person's own Codex folder, kept until stopped so a shutdown meanwhile stops them too.
    transient: Vec<Arc<CodexService>>,
    // The transient service each account home's holders share while any of them holds it.
    shared_transients: SharedTransients,
    // Whether the daemon's stop has begun, after which a retire leaves each service to it and no
    // transient service is made.
    is_shutting_down: bool,
}

/// A home resolver answering the one home a test names for every account and for terminal reach.
#[cfg(any(test, feature = "test-support"))]
pub(crate) struct OneHome(pub(crate) CodexServiceHome);

impl CodexServiceRegistry {
    /// A registry resolving homes through `homes`, whose services share `dependencies`.
    pub(crate) fn new(
        homes: Arc<dyn CodexHomeResolver>,
        dependencies: Arc<CodexServiceDependencies>,
    ) -> Self {
        Self {
            homes,
            dependencies,
            services: Arc::default(),
            stored_turn_waits: Mutex::default(),
        }
    }

    /// The service of `provider_account_id`'s home, made but not started when it is the home's
    /// first use. Fails as the home's resolve does.
    pub(crate) async fn service_for(
        &self,
        provider_account_id: &ProviderAccountId,
    ) -> Result<Arc<CodexService>, DriverError> {
        let home = self.homes.codex_home_for(provider_account_id).await?;
        if let Some(existing) = self.lock().by_home.get(&home.codex_home) {
            return Ok(Arc::clone(existing));
        }
        Ok(self.service_on_home(home))
    }

    /// The one switching service, on [`CODEX_SWITCHING_HOME_FOLDER`] under the data folder, made
    /// but not started when it is the home's first use, the home's folder made first. Fails when
    /// the folder cannot be made.
    pub(crate) async fn switching_service(&self) -> Result<Arc<CodexService>, DriverError> {
        let codex_home = switching_home(&self.dependencies.data_folder);
        if let Some(existing) = self.lock().by_home.get(&codex_home) {
            return Ok(Arc::clone(existing));
        }
        let folder = codex_home.clone();
        tokio::task::spawn_blocking(move || create_private_folder(&folder))
            .await
            .map_err(io::Error::other)
            .and_then(|made| made)
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        Ok(self.service_on_home(CodexServiceHome {
            codex_home,
            kind: CodexHomeKind::Switching,
        }))
    }

    /// The switching service while it serves, never made or started here; `None` while it does
    /// not.
    pub(crate) fn serving_switching_service(&self) -> Option<Arc<CodexService>> {
        self.service_on(&switching_home(&self.dependencies.data_folder))
            .filter(|service| service.is_serving())
    }

    /// The service of the home that holds a conversation of `provider_account_id`'s, as `home`
    /// says: the switching service, or the account's own. Fails as that service's
    /// [`Self::switching_service`] or [`Self::service_for`] does.
    pub(crate) async fn service_for_conversation(
        &self,
        provider_account_id: &ProviderAccountId,
        home: CodexConversationHome,
    ) -> Result<Arc<CodexService>, DriverError> {
        match home {
            CodexConversationHome::Account => self.service_for(provider_account_id).await,
            CodexConversationHome::Switching => self.switching_service().await,
        }
    }

    // The service registered on `home`, made when none is: the terminal service on the person's
    // own folder, the daemon's own lasting one on an account's home or the switching home.
    fn service_on_home(&self, home: CodexServiceHome) -> Arc<CodexService> {
        let home_socket = home_socket_path(&home.codex_home);
        let kind = own_service_kind(&home.kind);
        let config_overrides = home_config_overrides(&home.kind);
        let mut services = self.lock();
        // Another caller may have made it while the home resolved.
        match services.by_home.entry(home.codex_home.clone()) {
            Entry::Occupied(registered) => Arc::clone(registered.get()),
            Entry::Vacant(slot) => {
                let service = CodexService::new(
                    home,
                    CodexServiceSocket {
                        path: home_socket.clone(),
                        home_socket,
                    },
                    kind,
                    Arc::clone(&self.dependencies),
                    config_overrides,
                );
                Arc::clone(slot.insert(service))
            }
        }
    }

    /// A service of its own for one capability read, on [`CODEX_CAPABILITY_READ_FOLDER`] under
    /// the data folder, made empty first, signed in to no account and never one the registry
    /// holds, so no session runs on it; made but not started. The caller stops it and removes the
    /// folder with [`CodexServiceRegistry::remove_capability_read_home`] whether the read
    /// succeeded or failed. Fails when the folder cannot be emptied or made.
    pub(crate) async fn capability_read_service(&self) -> Result<Arc<CodexService>, DriverError> {
        let codex_home = capability_read_home(&self.dependencies.data_folder);
        self.remove_capability_read_home().await?;
        tokio::fs::create_dir_all(&codex_home)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        Ok(self.service_on_own_folder(codex_home, CodexHomeKind::CapabilityRead))
    }

    /// Removes the capability read's folder and everything its service wrote there; a folder
    /// already gone is removed. Fails as the removal fails.
    pub(crate) async fn remove_capability_read_home(&self) -> Result<(), DriverError> {
        tokio::fs::remove_dir_all(capability_read_home(&self.dependencies.data_folder))
            .await
            .none_if_missing()
            .map(drop)
            .map_err(|error| DriverError::Internal(Box::new(error)))
    }

    /// A service of its own for one MCP server's sign-in, on `codex_home`, a folder of the
    /// daemon's own the caller made and filled, signed in to no account and never one the
    /// registry holds; made but not started. The caller stops it and removes the folder whatever
    /// the sign-in's outcome.
    pub(crate) fn mcp_sign_in_service(&self, codex_home: PathBuf) -> Arc<CodexService> {
        self.service_on_own_folder(codex_home, CodexHomeKind::McpSignIn)
    }

    /// A service of its own for one status read of a pasted API key, on `codex_home`, a folder of
    /// the daemon's own the caller made, keeping the key it is handed in memory alone and never
    /// one the registry holds; made but not started. The caller stops it and removes the folder.
    pub(crate) fn token_status_service(&self, codex_home: PathBuf) -> Arc<CodexService> {
        self.service_on_own_folder(codex_home, CodexHomeKind::TokenStatusRead)
    }

    /// The folder under the data folder of the lasting services' records.
    pub(crate) fn service_record_folder(&self) -> PathBuf {
        service_record_folder(&self.dependencies.data_folder)
    }

    /// The folder under the data folder each MCP sign-in's own folder is made in.
    pub(crate) fn mcp_sign_in_folder(&self) -> PathBuf {
        self.dependencies.data_folder.join(CODEX_MCP_SIGN_IN_FOLDER)
    }

    // A service of the daemon's own kind on `codex_home`, one of the daemon's own folders of
    // `kind`, listening on that folder's own socket with the switches of that kind.
    fn service_on_own_folder(&self, codex_home: PathBuf, kind: CodexHomeKind) -> Arc<CodexService> {
        let home_socket = home_socket_path(&codex_home);
        let config_overrides = home_config_overrides(&kind);
        CodexService::new(
            CodexServiceHome { codex_home, kind },
            CodexServiceSocket {
                path: home_socket.clone(),
                home_socket,
            },
            CodexServiceKind::Account,
            Arc::clone(&self.dependencies),
            config_overrides,
        )
    }
    /// Whether terminal reach is on, read from the service: the person's own folder's service is
    /// the one terminal reach names, and it is up or on its way back up. One that failed to start,
    /// ended in a crash loop or was stopped reads as off.
    pub(crate) fn is_terminal_service_on(&self) -> bool {
        self.terminal_reach_service().is_some()
    }

    /// The service on the person's own folder while terminal reach is on, read as
    /// [`Self::is_terminal_service_on`] reads it; `None` while it is off.
    pub(crate) fn terminal_reach_service(&self) -> Option<Arc<CodexService>> {
        self.terminal_home_service()
            .filter(|service| service.is_serving())
    }

    /// The service on the folder terminal reach names, running or not: one that went down still
    /// tells how long the terminals joined to it have been without it.
    pub(crate) fn terminal_home_service(&self) -> Option<Arc<CodexService>> {
        self.lock()
            .by_home
            .values()
            .find(|service| is_terminal_reach_home(service.home()))
            .cloned()
    }

    /// Starts the terminal service on the person's own Codex folder as the switch turns terminal
    /// reach on: the folder's service until now leaves it at once and is retired once free, as
    /// the switch-off retires one; Codex's default folder is made first where it is missing. A
    /// start that fails takes the new service off the folder again, stopped, so no service is left
    /// on the folder. Fails as the folder's make or the start does.
    pub(crate) async fn start_terminal_service(&self) -> Result<(), DriverError> {
        let home = self.homes.terminal_reach_home();
        // The service's record is named from the folder's resolved path, and a first start may
        // come before Codex ever made the folder.
        if self.homes.may_make_terminal_reach_home() {
            let folder = home.codex_home.clone();
            tokio::task::spawn_blocking(move || std::fs::create_dir_all(&folder))
                .await
                .map_err(io::Error::other)
                .and_then(|made| made)
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
        }
        if let Some(previous) = self.leave_home(&home.codex_home) {
            self.retire_once_free(previous);
        }
        let service = self.service_on_home(home);
        let Err(error) = service
            .ensure_started(self.dependencies.startup_timeout)
            .await
        else {
            return Ok(());
        };
        let is_registered = {
            let mut services = self.lock();
            let codex_home = &service.home().codex_home;
            let is_registered = services
                .by_home
                .get(codex_home)
                .is_some_and(|registered| Arc::ptr_eq(registered, &service));
            if is_registered {
                services.by_home.remove(codex_home);
            }
            is_registered
        };
        if is_registered {
            service.stop().await;
        }
        Err(error.into())
    }

    /// Takes the terminal service off the person's own Codex folder as the switch turns terminal
    /// reach off and answers at once, so no planned restart takes its place; the service is
    /// retired on the driver's tracked tasks once no terminal session is inside it and no command
    /// a session left on it runs, the terminal service ended with it. A folder with no terminal
    /// service is left as it is. Answers the retirement's task.
    pub(crate) fn stop_terminal_service(&self) -> Option<JoinHandle<()>> {
        let home = self.homes.terminal_reach_home();
        let is_terminal = self
            .lock()
            .by_home
            .get(&home.codex_home)
            .is_some_and(|service| is_terminal_reach_home(service.home()));
        if !is_terminal {
            return None;
        }
        self.leave_home(&home.codex_home)
            .map(|service| self.retire_once_free(service))
    }

    /// Takes the service on `provider_account_id`'s own home off it and stops it on the driver's
    /// tracked tasks, for an account that was removed, so nothing runs on its home afterward, with
    /// every transient service a read or an account act holds there, which is no longer shared and
    /// whose holders fail. Answers the stops' task; `None` where no service of the driver is on
    /// that home.
    pub(crate) fn stop_account_service(
        &self,
        provider_account_id: &ProviderAccountId,
    ) -> Option<JoinHandle<()>> {
        let codex_home = self
            .lock()
            .by_home
            .iter()
            .find(|(_, service)| match &service.home().kind {
                CodexHomeKind::Account(owner) | CodexHomeKind::ApiKeyAccount(owner) => {
                    owner == provider_account_id
                }
                CodexHomeKind::PersonalFolder
                | CodexHomeKind::Switching
                | CodexHomeKind::CapabilityRead
                | CodexHomeKind::McpSignIn
                | CodexHomeKind::TokenStatusRead => false,
            })
            .map(|(codex_home, _)| codex_home.clone());
        let lasting = codex_home.and_then(|codex_home| self.leave_home(&codex_home));
        let transients = self.withdraw_account_transients(provider_account_id);
        if lasting.is_none() && transients.is_empty() {
            return None;
        }
        let services = Arc::clone(&self.services);
        Some(self.dependencies.tasks.spawn(async move {
            if let Some(service) = &lasting {
                retire_service(&services, service).await;
            }
            join_all(transients.iter().map(|transient| transient.stop())).await;
        }))
    }

    // Takes the service off `codex_home`, kept among the replaced while it ends.
    fn leave_home(&self, codex_home: &Path) -> Option<Arc<CodexService>> {
        let mut services = self.lock();
        let service = services.by_home.remove(codex_home)?;
        services.replaced.push(Arc::clone(&service));
        Some(service)
    }

    // Retires `service`, which left its home, on the driver's tracked tasks once it is free to
    // stop; a failed wait is reported and puts it back as the home's service where none took its
    // place, and a shutdown meanwhile ends the wait, the shutdown stopping it.
    fn retire_once_free(&self, service: Arc<CodexService>) -> JoinHandle<()> {
        let services = Arc::clone(&self.services);
        self.dependencies.tasks.spawn(async move {
            let freed = tokio::select! {
                freed = service.when_free_to_stop() => freed,
                () = service.when_shut_down() => return,
            };
            if let Err(error) = freed {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "whether the codex terminal service is free could not be read; it keeps \
                     running"
                );
                let mut held = lock(&services);
                let registered = &mut *held;
                if let Entry::Vacant(slot) =
                    registered.by_home.entry(service.home().codex_home.clone())
                {
                    registered
                        .replaced
                        .retain(|replaced| !Arc::ptr_eq(replaced, &service));
                    slot.insert(service);
                }
                return;
            }
            retire_service(&services, &service).await;
        })
    }

    /// The person's own Codex folder, the one home the terminal service runs on.
    pub(crate) fn personal_home(&self) -> PathBuf {
        self.homes.terminal_reach_home().codex_home
    }

    /// Every service the registry holds, the replaced ones left out.
    pub(crate) fn services(&self) -> Vec<Arc<CodexService>> {
        self.lock().by_home.values().cloned().collect()
    }

    /// The service the registry holds as `codex_home`'s, a replaced one left out; `None` when none
    /// is.
    pub(crate) fn home_service(&self, codex_home: &Path) -> Option<Arc<CodexService>> {
        self.lock().by_home.get(codex_home).cloned()
    }

    /// The service the registry holds on `codex_home`, or one that left it and still runs; `None`
    /// when no service of the driver is on that home.
    pub(crate) fn service_on(&self, codex_home: &Path) -> Option<Arc<CodexService>> {
        let services = self.lock();
        services.by_home.get(codex_home).cloned().or_else(|| {
            services
                .replaced
                .iter()
                .find(|replaced| replaced.home().codex_home == codex_home)
                .cloned()
        })
    }

    /// Whether no service holds `codex_home`: none of the driver's is on it, a transient one a read
    /// or an account act holds among them, no service a record of the home keeps still runs, a
    /// former daemon's second service on a socket of its own among them, and nothing listens on the
    /// home's control socket, a service of the person's own among them; a read or a connect that
    /// tells nothing either way reads as held. The records are read as
    /// [`read_running_kept_services`] reads them. Blocking: called on a blocking thread of the
    /// daemon's runtime.
    pub(crate) fn is_home_quiet(&self, codex_home: &Path) -> bool {
        let runtime = Handle::current();
        self.service_on(codex_home).is_none()
            && !self.has_transient_on(codex_home)
            && runtime
                .block_on(read_running_kept_services(
                    &self.dependencies.data_folder,
                    codex_home,
                ))
                .is_ok_and(|running| running.is_empty())
            && runtime
                .block_on(is_listening(&home_socket_path(codex_home)))
                .is_ok_and(|is_listened_on| !is_listened_on)
    }

    /// Starts a second service on `service`'s home, which becomes the home's service once it is
    /// up; the first stays until its conversations have moved off it. On an account's home the
    /// second always listens on a socket of its own, since only the daemon dials it, and the
    /// first's record is marked replaced, so a daemon restarted meanwhile joins the second. On the
    /// person's own folder, where the home's control socket is a link, the second listens on a
    /// socket of its own and the link is pointed at it once it is up, unless a service answering
    /// in the first's place, Codex's managed daemon in use, holds the link; where the system
    /// refuses to move it, the path being the socket itself, the first is stopped once no
    /// terminal session is inside it and no command left on it runs, and the second takes the
    /// home's own socket, terminals reconnecting by themselves. On the switching home the second
    /// starts once any held switch has landed. Fails as the start does, the
    /// first then kept as the home's service; when the first's record could not be marked or the
    /// home's service changed while the second started, the second then stopped; and when the
    /// home's socket could not be pointed at the second, which then runs on unreached.
    pub(crate) async fn replace(
        &self,
        service: &Arc<CodexService>,
    ) -> Result<Arc<CodexService>, CodexError> {
        let home = service.home().clone();
        let home_socket = home_socket_path(&home.codex_home);
        let kind = own_service_kind(&home.kind);
        let is_terminal = kind == CodexServiceKind::Terminal;
        let can_move_link = is_terminal && CAN_LINK_A_SOCKET;
        // The person's terminals reach a terminal service only through the home's own path.
        let is_beside = !is_terminal || CAN_LINK_A_SOCKET;
        let path = if is_beside {
            own_socket_path(&home.codex_home).map_err(|error| CodexError::Transport {
                detail: "The second Codex service's socket could not be named.".to_owned(),
                cause: Some(Box::new(error)),
            })?
        } else {
            service.when_free_to_stop().await?;
            service.stop().await;
            home_socket.clone()
        };
        if home.kind == CodexHomeKind::Switching {
            // Outside the start's bound, since a held switch waits for the running turns to end.
            self.dependencies
                .switching
                .wait_for_held_switch_to_land()
                .await;
        }
        let replacement = CodexService::new(
            home.clone(),
            CodexServiceSocket {
                path: path.clone(),
                home_socket: home_socket.clone(),
            },
            kind,
            Arc::clone(&self.dependencies),
            home_config_overrides(&home.kind),
        );
        // The terminals joined to the home move with it; the replacement's own clock never stands
        // for them, since it is registered only once up.
        replacement
            .terminal_conversations()
            .take_listing_from(service.terminal_conversations());
        if let Err(error) = replacement
            .ensure_started(self.dependencies.startup_timeout)
            .await
        {
            // A start still under way at the bound is stood down, so nothing it launches outlives
            // the replacement.
            replacement.stop().await;
            return Err(error);
        }
        if !is_terminal && let Err(error) = mark_own_record_replaced(service).await {
            replacement.stop().await;
            return Err(error);
        }
        let is_swapped = {
            let mut services = self.lock();
            let is_registered = services
                .by_home
                .get(&home.codex_home)
                .is_some_and(|registered| Arc::ptr_eq(registered, service));
            if is_registered {
                services
                    .by_home
                    .insert(home.codex_home, Arc::clone(&replacement));
                if is_beside {
                    services.replaced.push(Arc::clone(service));
                }
                service.set_holds_home_link(false);
                service.mark_replaced();
            }
            is_registered
        };
        if !is_swapped {
            // The switch-off stopped the first meanwhile, so nothing takes the second.
            replacement.stop().await;
            return Err(CodexError::Transport {
                detail: "The Codex folder's service changed while its second service started."
                    .to_owned(),
                cause: None,
            });
        }
        if can_move_link && may_take_socket_link(&home_socket, service).await? {
            point_socket_link_at_service(&home_socket, &path).map_err(|error| {
                CodexError::Transport {
                    detail: "The Codex folder's socket could not be pointed at the second \
                             service."
                        .to_owned(),
                    cause: Some(Box::new(error)),
                }
            })?;
            replacement.set_holds_home_link(true);
        }
        Ok(replacement)
    }

    /// Stops a service that left its home and forgets it: one a planned restart took over from,
    /// once no conversation is left on it, ends by Codex's own drain, after its running replies.
    pub(crate) async fn retire(&self, service: &Arc<CodexService>) {
        retire_service(&self.services, service).await;
    }

    /// Shuts every service down for good, the replaced ones included, and answers once every one
    /// has: the daemon's own are stopped, a joined one only disconnected, under `Restart` every
    /// lasting service, the terminal service and each account home's, keeps running in its record
    /// for the next start to join, and under `Stop` every service a record still keeps that none
    /// of these holds is stopped at the same time, one a former daemon kept that this one never
    /// joined among them; every drain's wait is called off, its service draining on by itself.
    /// Each service's stop ends by `deadline` and reports its own failure.
    pub(crate) async fn shutdown(&self, intent: DaemonStopIntent, deadline: Instant) {
        // A stop never waits on a drain: each drains on by itself, its record left marked.
        self.dependencies.drains.call_off();
        let services: Vec<Arc<CodexService>> = {
            let mut services = self.lock();
            services.is_shutting_down = true;
            let replaced = std::mem::take(&mut services.replaced);
            let transient = std::mem::take(&mut services.transient);
            services
                .by_home
                .values()
                .cloned()
                .chain(replaced)
                .chain(transient)
                .collect()
        };
        let live_stops = join_all(
            services
                .iter()
                .map(|service| service.shutdown(intent, deadline)),
        );
        match intent {
            // Beside the live services' stops, so a kept service gets the whole deadline too.
            DaemonStopIntent::Stop => {
                let data_folder = self.dependencies.data_folder.clone();
                let kept_stop = stop_kept_services(
                    data_folder,
                    KeptServicesStop::DaemonStop { deadline },
                    &services,
                );
                let (_stopped, failures) = tokio::join!(live_stops, kept_stop);
                for failure in failures {
                    report_kept_service_unstopped(&failure);
                }
            }
            DaemonStopIntent::Restart => {
                live_stops.await;
            }
        }
    }

    /// The logs of the lasting services that may run now: each one the registry holds, a replaced
    /// one included, that is serving, and the one on each Codex folder whose records' folder holds
    /// a record, which a former daemon's service this daemon has not joined writes. Blocking: it
    /// lists the records' folder. Fails when that listing fails, since a service it would name may
    /// still write its log.
    pub(crate) fn running_service_log_files(&self) -> io::Result<Vec<PathBuf>> {
        let mut files: Vec<PathBuf> = {
            let services = self.lock();
            services
                .by_home
                .values()
                .chain(&services.replaced)
                .filter(|service| service.is_serving())
                .filter_map(|service| service.lasting_log_file())
                .collect()
        };
        files.extend(
            recorded_home_keys(&self.dependencies.data_folder)?
                .iter()
                .map(|home_key| {
                    provider_service_log_file_of_key(
                        &self.dependencies.logs_folder,
                        &DESCRIPTOR.provider_id(),
                        home_key,
                    )
                }),
        );
        files.sort();
        files.dedup();
        Ok(files)
    }

    fn lock(&self) -> MutexGuard<'_, RegisteredServices> {
        lock(&self.services)
    }
}

#[cfg(test)]
impl CodexServiceRegistry {
    /// A registry holding `scripted`'s service as its home's, every account resolving to that
    /// home.
    pub(crate) fn holding(scripted: &ScriptedCodexService) -> Arc<Self> {
        let home = scripted.service.home().clone();
        Self::holding_on(scripted, Arc::new(OneHome(home)))
    }

    /// A registry holding `scripted`'s service as its home's, each account's home resolved by
    /// `homes`.
    pub(crate) fn holding_on(
        scripted: &ScriptedCodexService,
        homes: Arc<dyn CodexHomeResolver>,
    ) -> Arc<Self> {
        Self::holding_service_on(&scripted.service, Arc::clone(&scripted.dependencies), homes)
    }

    /// A registry on `dependencies` holding `service` as its home's, each account's home resolved
    /// by `homes`.
    pub(crate) fn holding_service_on(
        service: &Arc<CodexService>,
        dependencies: Arc<CodexServiceDependencies>,
        homes: Arc<dyn CodexHomeResolver>,
    ) -> Arc<Self> {
        let registry = Arc::new(Self::new(homes, dependencies));
        registry.hold(service);
        registry
    }

    /// Holds `service` as its home's, beside the services the registry holds.
    pub(crate) fn hold(&self, service: &Arc<CodexService>) {
        self.lock()
            .by_home
            .insert(service.home().codex_home.clone(), Arc::clone(service));
    }
}

#[cfg(any(test, feature = "test-support"))]
impl CodexHomeResolver for OneHome {
    fn codex_home_for<'call>(
        &'call self,
        _provider_account_id: &'call ProviderAccountId,
    ) -> BoxFuture<'call, Result<CodexServiceHome, DriverError>> {
        let home = self.0.clone();
        Box::pin(async move { Ok(home) })
    }

    fn terminal_reach_home(&self) -> CodexServiceHome {
        self.0.clone()
    }

    fn may_make_terminal_reach_home(&self) -> bool {
        false
    }
}

/// Whether a planned restart may move the home's link off `first`: it names the first's socket,
/// or nothing answers on it; a service answering in its place, Codex's managed daemon in use,
/// keeps it. Fails with the link's read error and the connect's other failures.
async fn may_take_socket_link(
    home_socket: &Path,
    first: &CodexService,
) -> Result<bool, CodexError> {
    let read = async {
        let names_first = read_socket_link(home_socket)?.is_some_and(|target| {
            first
                .physical_socket()
                .is_some_and(|first_socket| first_socket == target)
        });
        Ok::<_, io::Error>(names_first || !is_listening(home_socket).await?)
    };
    read.await.map_err(|error| CodexError::Transport {
        detail: "The Codex folder's socket link could not be checked.".to_owned(),
        cause: Some(Box::new(error)),
    })
}

// Forgets `service`, which left its home, among `services`, stops it and tells its events it is
// retired; once the daemon's stop has begun it is left to that stop, which under a restart keeps
// it running in its record. The check and the forget share one hold, so a stop begun meanwhile
// never meets it twice.
async fn retire_service(services: &Mutex<RegisteredServices>, service: &Arc<CodexService>) {
    {
        let mut services = lock(services);
        if services.is_shutting_down {
            return;
        }
        services
            .replaced
            .retain(|replaced| !Arc::ptr_eq(replaced, service));
    }
    service.stop().await;
    service.dependencies().events.retired(service);
}

// The kind of the daemon's own service on a home of `kind`: the terminal service on the person's
// own folder, a lasting account service on every other home.
fn own_service_kind(kind: &CodexHomeKind) -> CodexServiceKind {
    match kind {
        CodexHomeKind::PersonalFolder => CodexServiceKind::Terminal,
        CodexHomeKind::Account(_)
        | CodexHomeKind::ApiKeyAccount(_)
        | CodexHomeKind::Switching
        | CodexHomeKind::CapabilityRead
        | CodexHomeKind::McpSignIn
        | CodexHomeKind::TokenStatusRead => CodexServiceKind::Account,
    }
}

// Whether `home` is the person's own folder, the one terminal reach names: the folder's own
// service runs there, and a transient one beside it.
fn is_terminal_reach_home(home: &CodexServiceHome) -> bool {
    home.kind == CodexHomeKind::PersonalFolder
}

/// The `-c` switches every Codex process on a home of `kind` carries of its own: an account home
/// keeps its sign-in in its own `auth.json`, the API-key home, the switching home and a pasted
/// key's status read keep the sign-in they are handed in the process's memory alone, and every
/// other home takes none.
pub(crate) fn home_config_overrides(kind: &CodexHomeKind) -> Vec<String> {
    match kind {
        CodexHomeKind::Account(_) => vec![CODEX_FILE_CREDENTIAL_STORE.to_owned()],
        CodexHomeKind::ApiKeyAccount(_)
        | CodexHomeKind::Switching
        | CodexHomeKind::TokenStatusRead => vec![CODEX_EPHEMERAL_CREDENTIAL_STORE.to_owned()],
        CodexHomeKind::PersonalFolder
        | CodexHomeKind::CapabilityRead
        | CodexHomeKind::McpSignIn => Vec::new(),
    }
}

/// The switches of [`home_config_overrides`], then every exporter off on a home of the daemon's
/// own, as the `-c` pairs any Codex process on a home of `kind` that is not a service starts with
/// before its own arguments: `codex exec`, the executor and the other short commands.
pub(crate) fn home_exec_switches(kind: &CodexHomeKind) -> Vec<String> {
    compose_home_exec_switches(kind, compose_command_telemetry_switches(kind))
}

/// The switches of [`home_config_overrides`], then `telemetry_overrides`, as the `-c` pairs a
/// Codex process on a home of `kind` that is not a service starts with.
pub(crate) fn compose_home_exec_switches(
    kind: &CodexHomeKind,
    telemetry_overrides: Vec<String>,
) -> Vec<String> {
    home_config_overrides(kind)
        .into_iter()
        .chain(telemetry_overrides)
        .flat_map(|config_override| ["-c".to_owned(), config_override])
        .collect()
}

/// The switching service's home: its folder under the daemon's `data_folder`.
pub(crate) fn switching_home(data_folder: &Path) -> PathBuf {
    data_folder.join(CODEX_SWITCHING_HOME_FOLDER)
}

/// The capability read's home: its folder under the daemon's `data_folder`.
pub(crate) fn capability_read_home(data_folder: &Path) -> PathBuf {
    data_folder.join(CODEX_CAPABILITY_READ_FOLDER)
}

/// The home's own control socket.
pub(crate) fn home_socket_path(codex_home: &Path) -> PathBuf {
    codex_home
        .join(CODEX_CONTROL_SOCKET_FOLDER)
        .join(CODEX_HOME_SOCKET_NAME)
}

/// A socket of its own beside the home's, `sidekicks-<8 hex>.sock`, as long as the home's own
/// name, so no daemon start reuses one a lasting service still listens on. Fails when the system
/// gave no random bytes.
pub(super) fn own_socket_path(codex_home: &Path) -> Result<PathBuf, getrandom::Error> {
    let name = format!("sidekicks-{:08x}.sock", getrandom::u32()?);
    Ok(codex_home.join(CODEX_CONTROL_SOCKET_FOLDER).join(name))
}

#[cfg(test)]
mod tests;
