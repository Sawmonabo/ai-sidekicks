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
use sidekicks_platforms::{CAN_LINK_A_SOCKET, create_private_folder};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::daemon_stop::DaemonStopIntent;
use sidekicks_provider::service_log::provider_service_log_file_of_key;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::mutex_lock::lock;
use tokio::runtime::Handle;
use tokio::time::Instant;

use crate::DESCRIPTOR;
use crate::account::{CODEX_EPHEMERAL_CREDENTIAL_STORE, CODEX_FILE_CREDENTIAL_STORE};
use crate::mcp::inspection::CodexMcpObservations;
use crate::service::home::{
    CodexConversationHome, CodexHomeKind, CodexServiceHome, CodexServiceKind,
};
use crate::service::record::recorded_home_keys;
use crate::service::registry::personal_folder::stored_turns::StoredTurnWaits;
use crate::service::registry::retire::{AccountAdmission, HomeLookup, retire_service};
use crate::service::registry::transient::SharedTransients;
use crate::service::socket_link::{SocketLinkMove, is_listening, prepare_socket_link};
use crate::service::start_lock::take_codex_start_lock;
use crate::service::supervisor::own_record::mark_own_record_replaced;
use crate::service::supervisor::start::kept_records::read_running_kept_services;
use crate::service::supervisor::start::kept_records::stop::{
    KeptServicesStop, report_kept_service_unstopped, stop_kept_services,
};
#[cfg(test)]
use crate::service::supervisor::test_service::ScriptedCodexService;
use crate::service::supervisor::{
    CodexService, CodexServiceDependencies, CodexServiceId, CodexServiceSocket,
};
use crate::service::telemetry_switches::compose_command_telemetry_switches;
use crate::session::errors::CodexError;

pub(crate) mod account_home_read;
mod distribution;
mod retire;
mod scratch;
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
        Arc<sidekicks_std::keyed_lock::KeyedLock<Option<sidekicks_contracts::place::WslPlace>>>,
}

#[derive(Default)]
struct RegisteredServices {
    by_home: HashMap<PathBuf, Arc<CodexService>>,
    // Services that left their home and are ending, so a shutdown meanwhile stops them too: those a
    // planned restart took over from until they are retired, and the one the switch-off stops.
    replaced: Vec<Arc<CodexService>>,
    // A lookup may only publish while its account still permits admission.
    admissions: HashMap<ProviderAccountId, AccountAdmission>,
    // A failed account withdrawal remains retryable even after forgetting its carried login.
    withdrawing: HashMap<CodexServiceId, ProviderAccountId>,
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
            terminal_changes: Arc::new(sidekicks_std::keyed_lock::KeyedLock::new()),
        }
    }

    /// The service of `provider_account_id`'s home, made but not started when it is the home's
    /// first use. Fails as the home's resolve does.
    pub(crate) async fn service_for(
        &self,
        provider_account_id: &ProviderAccountId,
    ) -> Result<Arc<CodexService>, DriverError> {
        let lookup = self.lock().begin_lookup(provider_account_id)?;
        let home = self.homes.codex_home_for(provider_account_id).await?;
        self.service_on_home(home, Some(lookup))
            .map_err(DriverError::from)
    }

    /// The one switching service, on [`CODEX_SWITCHING_HOME_FOLDER`] under the data folder, made
    /// but not started when it is the home's first use, the home's folder made first. Fails when
    /// the folder cannot be made.
    async fn switching_service(
        &self,
        account: Option<&ProviderAccountId>,
    ) -> Result<Arc<CodexService>, DriverError> {
        let codex_home = switching_home(&self.dependencies.data_folder);
        let lookup = {
            let mut services = self.lock();
            let lookup = account.map(|id| services.begin_lookup(id)).transpose()?;
            services.check_lookup(lookup.as_ref(), &codex_home)?;
            if let Some(existing) = services.by_home.get(&codex_home) {
                return Ok(Arc::clone(existing));
            }
            lookup
        };
        let folder = codex_home.clone();
        tokio::task::spawn_blocking(move || create_private_folder(&folder))
            .await
            .map_err(io::Error::other)
            .and_then(|made| made)
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        self.service_on_home(
            CodexServiceHome {
                codex_home,
                kind: CodexHomeKind::Switching,
            },
            lookup,
        )
        .map_err(DriverError::from)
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
            CodexConversationHome::Switching => {
                self.switching_service(Some(provider_account_id)).await
            }
        }
    }

    // The service registered on `home`, made when none is: the terminal service on the person's
    // own folder, the daemon's own lasting one on an account's home or the switching home.
    fn service_on_home(
        &self,
        home: CodexServiceHome,
        lookup: Option<HomeLookup<'_>>,
    ) -> Result<Arc<CodexService>, CodexError> {
        let socket = home_socket_path(&home.codex_home);
        self.register_home(home, lookup, socket, Arc::clone(&self.dependencies))
    }

    fn register_home(
        &self,
        home: CodexServiceHome,
        lookup: Option<HomeLookup<'_>>,
        home_socket: PathBuf,
        dependencies: Arc<CodexServiceDependencies>,
    ) -> Result<Arc<CodexService>, CodexError> {
        let kind = own_service_kind(&home.kind);
        let config_overrides = home_config_overrides(&home.kind);
        let mut services = self.lock();
        services.check_lookup(lookup.as_ref(), &home.codex_home)?;
        // Another caller may have made it while the home resolved.
        Ok(match services.by_home.entry(home.codex_home.clone()) {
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
    /// starts once any held switch has landed. Fails on a start, stop, record or socket error
    /// or if the home's service changed. A failed start leaves the original service in place
    /// only where the second can start beside it. A fixed socket requires retiring the first
    /// before the second can start.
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
        // A terminal's replacement and a switch must agree on which process owns the socket.
        // Wait outside the switch lock while clients are working on a non-movable socket.
        let _change = if is_terminal {
            Some(self.begin_terminal_replacement(service, is_beside).await?)
        } else {
            None
        };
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
            // Close admission permanently before relinquishing the single listening
            // address. On failure this exact supervisor retains the only stop authority.
            let prior = self
                .leave_home(service)
                .ok_or_else(|| CodexError::Transport {
                    detail: "The Codex terminal service changed before it could restart."
                        .to_owned(),
                    cause: None,
                })?;
            let _retiring = prior.retire_terminal();
            prior.mark_replaced();
            retire_service(&self.services, &prior).await?;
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
            self.discard_replacement(replacement, is_beside).await;
            return Err(error);
        }
        if !is_terminal
            && guest.is_none()
            && let Err(error) = mark_own_record_replaced(service).await
        {
            self.discard_replacement(replacement, is_beside).await;
            return Err(error);
        }
        let swap = async {
            let change = if can_move_link {
                Some(prepare_replacement_link(service, &replacement).await?)
            } else {
                None
            };
            let (services, original, next) = (
                Arc::clone(&self.services),
                Arc::clone(service),
                Arc::clone(&replacement),
            );
            let cancel = tokio_util::sync::CancellationToken::new();
            let _guard = cancel.clone().drop_guard();
            tokio::task::spawn_blocking(move || {
                let mut services = lock(&services);
                if cancel.is_cancelled()
                    || services.is_shutting_down
                    || match services.by_home.get(&home.codex_home) {
                        Some(current) => !is_beside || !Arc::ptr_eq(current, &original),
                        None => is_beside,
                    }
                {
                    return Err(io::Error::other("the Codex folder's service changed"));
                }
                if let Some(change) = change {
                    change.apply(&cancel)?;
                    next.set_holds_home_link(true);
                }
                services.by_home.insert(home.codex_home, next);
                original.set_holds_home_link(false);
                if is_beside {
                    original.mark_replaced();
                    services.replaced.push(original);
                }
                Ok(())
            })
            .await?
        };
        if let Err(error) = swap.await {
            self.discard_replacement(replacement, is_beside).await;
            return Err(CodexError::Transport {
                detail: "The Codex folder could not switch to its second service.".to_owned(),
                cause: Some(Box::new(error)),
            });
        }
        Ok(replacement)
    }

    /// Shuts every service down for good, the replaced ones included, and answers once every one
    /// has: the daemon's own are stopped, a joined one only disconnected, under `Restart` every
    /// lasting service, the terminal service and each account home's, keeps running in its record
    /// for the next start to join, and under `Stop` every service a record still keeps that none
    /// of these holds is stopped at the same time, one a former daemon kept that this one never
    /// joined among them; every drain's wait is called off, its service draining on by itself.
    /// Each service's stop ends by `deadline` and reports its own failure.
    pub(crate) async fn shutdown(&self, intent: DaemonStopIntent, deadline: Instant) {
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
        // Only after closing admission can a retirement safely leave its marked drain.
        self.dependencies.drains.call_off();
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

// A planned restart takes the link only from the exact process the first service owned,
// or while it lies vacant. A personal listener, even on the same path, keeps its link.
async fn prepare_replacement_link(
    first: &CodexService,
    replacement: &CodexService,
) -> io::Result<SocketLinkMove> {
    let held = take_codex_start_lock(
        &replacement.home().codex_home,
        replacement.dependencies().startup_timeout,
    )
    .await?;
    let socket = replacement
        .physical_socket()
        .ok_or(io::ErrorKind::NotConnected)?;
    let process = replacement
        .lasting_process()
        .ok_or(io::ErrorKind::NotConnected)?;
    prepare_socket_link(
        &held,
        replacement.home_socket_path(),
        &socket,
        &process,
        first.lasting_process().as_slice(),
    )
    .await?
    .ok_or_else(|| io::Error::other("another service holds the Codex folder's socket"))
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
