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
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::mutex_lock::lock;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::DESCRIPTOR;
use crate::account::{CODEX_EPHEMERAL_CREDENTIAL_STORE, CODEX_FILE_CREDENTIAL_STORE};
use crate::mcp::inspection::CodexMcpObservations;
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
mod distribution;
pub(crate) use distribution::personal_folder;
mod kept_joins;
pub(crate) mod personal_folder;
pub(crate) mod steps;
pub(crate) mod terminal_sessions;
mod transient;

/// The folder under a Codex home that holds its control sockets.
const CODEX_CONTROL_SOCKET_FOLDER: &str = "app-server-control";

/// The home's own control socket's name in that folder.
const CODEX_HOME_SOCKET_NAME: &str = "app-server-control.sock";

/// The folder under the daemon's data folder the capability read's service runs in as its home,
/// made empty before each read and removed after it.
pub(crate) const CODEX_CAPABILITY_READ_FOLDER: &str = "codex-capability-read";

/// The folder under the daemon's data folder the switching service runs in as its home, apart
/// from every account home.
pub(crate) const CODEX_SWITCHING_HOME_FOLDER: &str = "codex-switching";

/// The folder under the daemon's data folder each MCP sign-in through Codex's own client makes
/// its own folder in, removed after the sign-in.
pub(crate) const CODEX_MCP_SIGN_IN_FOLDER: &str = "codex-sign-in";

/// Resolves an account's Codex folder and the native terminal's personal folder.
pub(crate) trait CodexHomeResolver: Send + Sync {
    /// The home of `provider_account_id`'s account, never a folder outside the account's home, of
    /// the API-key kind where the account signs in with a pasted key. Fails with
    /// `provider.account.notFound` or `provider.account.credentialHome.unavailable`, and as the
    /// accounts' read fails.
    fn codex_home_for<'call>(
        &'call self,
        provider_account_id: &'call ProviderAccountId,
    ) -> BoxFuture<'call, Result<CodexServiceHome, DriverError>>;

    /// The native terminal's home and whether Codex uses its default, read together so a
    /// login refresh cannot cause an explicit override to be created.
    fn terminal_folder(&self) -> (CodexServiceHome, bool);

    /// The person's own Codex folder used for native provider reads.
    fn terminal_reach_home(&self) -> CodexServiceHome {
        self.terminal_folder().0
    }
}

/// One service per credential home, made on first use and kept while the driver lives.
pub(crate) struct CodexServiceRegistry {
    homes: Arc<dyn CodexHomeResolver>,
    dependencies: Arc<CodexServiceDependencies>,
    /// Recent native MCP reports, shared across transient reads on the same home.
    pub(crate) mcp_observations: CodexMcpObservations,
    // Shared with the tasks that retire a service the switch took off its home.
    services: Arc<Mutex<RegisteredServices>>,
    // The waits on stored turns in the person's own Codex folder, which its reads read.
    stored_turn_waits: Mutex<StoredTurnWaits>,
    terminal_changes:
        sidekicks_std::keyed_lock::KeyedLock<Option<sidekicks_contracts::place::WslPlace>>,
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
    /// Gets the project-only server with no trip through a personal config file.
    pub(crate) async fn private_mcp_entry(
        &self,
        binding: &sidekicks_contracts::mcp::server::McpServerBindingRef,
    ) -> Result<Option<sidekicks_provider::driver::mcp_server::write::McpServerEntry>, DriverError>
    {
        self.dependencies
            .private_mcp_servers
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?
            .read(binding)
            .await
    }

    /// A registry resolving homes through `homes`, whose services share `dependencies`.
    pub(crate) fn new(
        homes: Arc<dyn CodexHomeResolver>,
        dependencies: Arc<CodexServiceDependencies>,
    ) -> Self {
        Self {
            homes,
            dependencies,
            mcp_observations: CodexMcpObservations::default(),
            services: Arc::default(),
            stored_turn_waits: Mutex::default(),
            terminal_changes: sidekicks_std::keyed_lock::KeyedLock::new(),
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
    pub(crate) fn serving_switching_service(
        &self,
        guest: Option<&GuestHome>,
    ) -> Option<Arc<CodexService>> {
        let data = guest.map_or_else(
            || self.dependencies.data_folder.clone(),
            |guest| guest.host_path(&guest.data),
        );
        self.serving_service_on(&switching_home(&data))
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
        let socket = home_socket_path(&home.codex_home);
        self.register_home(home, socket, Arc::clone(&self.dependencies))
    }

    fn register_home(
        &self,
        home: CodexServiceHome,
        home_socket: PathBuf,
        dependencies: Arc<CodexServiceDependencies>,
    ) -> Arc<CodexService> {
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
                    dependencies,
                    config_overrides,
                );
                Arc::clone(slot.insert(service))
            }
        }
    }

    /// Makes an empty scratch home on the preferred installation's disk. The caller stops
    /// this service and removes the home even on failure. Fails if the home cannot be prepared.
    pub(crate) async fn capability_read_service(&self) -> Result<Arc<CodexService>, DriverError> {
        let guest = self.preferred_guest(None).await?;
        let data = guest.as_ref().map_or_else(
            || self.dependencies.data_folder.clone(),
            |guest| guest.host_path(&guest.data),
        );
        let codex_home = capability_read_home(&data);
        remove_capability_read_home(&codex_home).await?;
        tokio::fs::create_dir_all(&codex_home)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        Ok(self.service_on_own_folder(codex_home, CodexHomeKind::CapabilityRead, guest))
    }

    /// A service of its own for one MCP server's sign-in, on `codex_home`, a folder of the
    /// daemon's own the caller made and filled, signed in to no account and never one the
    /// registry holds; made but not started. The caller stops it and removes the folder whatever
    /// the sign-in's outcome.
    pub(crate) fn mcp_sign_in_service(&self, codex_home: PathBuf) -> Arc<CodexService> {
        self.service_on_own_folder(codex_home, CodexHomeKind::McpSignIn, None)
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
    fn service_on_own_folder(
        &self,
        codex_home: PathBuf,
        kind: CodexHomeKind,
        guest: Option<Arc<GuestHome>>,
    ) -> Arc<CodexService> {
        let (home_socket, dependencies) = if let Some(guest) = guest {
            let local = PathBuf::from(sidekicks_platforms::wsl::process_path(&codex_home));
            let socket =
                sidekicks_platforms::PathRules::NATIVE.posix_form(&home_socket_path(&local));
            (
                PathBuf::from(socket),
                self.distribution_dependencies(guest, local, None),
            )
        } else {
            (
                home_socket_path(&codex_home),
                Arc::clone(&self.dependencies),
            )
        };
        let config_overrides = home_config_overrides(&kind);
        CodexService::new(
            CodexServiceHome { codex_home, kind },
            CodexServiceSocket {
                path: home_socket.clone(),
                home_socket,
            },
            CodexServiceKind::Account,
            dependencies,
            config_overrides,
        )
    }

    /// Retires every service using this account, including replacements and switching services
    /// in other places. Returns the tracked stop task when any service still holds the account.
    pub(crate) fn stop_account_services(
        &self,
        account: &ProviderAccountId,
    ) -> Option<JoinHandle<()>> {
        let lasting = {
            let mut registered = self.lock();
            let removed: Vec<_> = registered
                .by_home
                .extract_if(|_, service| service.provider_account_id().as_ref() == Some(account))
                .map(|(_, service)| service)
                .collect();
            registered.replaced.extend(removed);
            registered
                .replaced
                .iter()
                .filter(|service| service.provider_account_id().as_ref() == Some(account))
                .cloned()
                .collect::<Vec<_>>()
        };
        let transients = self.withdraw_account_transients(account);
        self.mcp_observations.forget_account(account);
        // Native launches reuse this sign-in holder even after the service has stopped.
        self.dependencies.switching.forget_account(account);
        for service in lasting.iter().chain(&transients) {
            if service.dependencies().guest.is_some() {
                service.dependencies().switching.forget_account(account);
            }
        }
        if lasting.is_empty() && transients.is_empty() {
            return None;
        }
        let services = Arc::clone(&self.services);
        Some(self.dependencies.tasks.spawn(async move {
            tokio::join!(
                join_all(
                    lasting
                        .iter()
                        .map(|service| retire_service(&services, service))
                ),
                join_all(transients.iter().map(|service| service.stop())),
            );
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

    /// Services with an in-memory sign-in for this account, including every place's switching
    /// service. The latter checks its carried account under the lock that hands it a new login.
    pub(crate) fn account_services(&self, account: &ProviderAccountId) -> Vec<Arc<CodexService>> {
        let services = self.lock();
        services
            .by_home
            .values()
            .chain(&services.transient)
            .chain(&services.replaced)
            .filter(|service| {
                service.home().provider_account_id() == Some(account)
                    || service.home().kind == CodexHomeKind::Switching
            })
            .cloned()
            .collect()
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
            && is_home_socket_quiet(codex_home)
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
        let guest = service.dependencies().guest.as_ref();
        let home_socket = service.home_socket_path().to_owned();
        let kind = own_service_kind(&home.kind);
        let is_terminal = kind == CodexServiceKind::Terminal;
        let can_move_link = is_terminal && guest.is_none() && CAN_LINK_A_SOCKET;
        // The person's terminals reach a terminal service only through the home's own path.
        let is_beside = !is_terminal || can_move_link;
        let path = if is_beside {
            let path =
                own_socket_path(&home.codex_home).map_err(|error| CodexError::Transport {
                    detail: "The second Codex service's socket could not be named.".to_owned(),
                    cause: Some(Box::new(error)),
                })?;
            if guest.is_some() {
                let path =
                    home_socket.with_file_name(path.file_name().expect("a socket has a name"));
                PathBuf::from(sidekicks_platforms::PathRules::NATIVE.posix_form(&path))
            } else {
                path
            }
        } else {
            service.when_free_to_stop().await?;
            service.stop().await;
            home_socket.clone()
        };
        if home.kind == CodexHomeKind::Switching {
            // Outside the start's bound, since a held switch waits for outstanding answers.
            service
                .dependencies()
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
            Arc::new(service.dependencies().clone()),
            if guest.is_some() && !is_terminal {
                home_config_overrides(&CodexHomeKind::Switching)
            } else {
                home_config_overrides(&home.kind)
            },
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
        if !is_terminal
            && guest.is_none()
            && let Err(error) = mark_own_record_replaced(service).await
        {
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

    fn terminal_folder(&self) -> (CodexServiceHome, bool) {
        (self.0.clone(), false)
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

/// Removes a capability read's scratch folder and everything written there. An already absent
/// folder needs no cleanup. Other removal failures reach the caller.
pub(crate) async fn remove_capability_read_home(home: &Path) -> Result<(), DriverError> {
    tokio::fs::remove_dir_all(home)
        .await
        .none_if_missing()
        .map(drop)
        .map_err(|error| DriverError::Internal(Box::new(error)))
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
        | CodexHomeKind::RemovedAccount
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
        | CodexHomeKind::RemovedAccount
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

/// Whether the home's socket has no listener. A failed check leaves its log database
/// alone. Called from a blocking thread on the same machine as the socket.
pub(crate) fn is_home_socket_quiet(home: &Path) -> bool {
    Handle::current()
        .block_on(is_listening(&home_socket_path(home)))
        .is_ok_and(|listening| !listening)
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
