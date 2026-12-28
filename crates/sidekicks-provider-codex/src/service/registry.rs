//! The Codex services of one driver, one per credential home: a session on an account the app
//! manages shares that account's lasting service, which a daemon restart keeps running, the one
//! switching service runs as lastingly in a home of the daemon's own on tokens the daemon hands it,
//! and the person's own Codex folder holds the terminal service while terminal reach is on, which
//! no session of the app runs on. A service listens on the home's own control socket, which a
//! terminal's plain `codex` joins, except for a planned restart's or a build move's second
//! service, which takes a socket of its own beside it under a name no daemon start reuses, the
//! terminal home's socket then pointed at it. Each MCP sign-in runs one short-lived service
//! outside the registry. A capability probe runs a private transient service. A read or an
//! account act no session names, on an account's home with no lasting
//! service to run on or on the person's own folder with no fitting service there, runs a transient
//! one on a socket of its own beside the home's, which the registry holds only until it has
//! stopped; on an account's home every holder of the same kind shares that one.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use futures::future::{BoxFuture, join_all};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::CAN_LINK_A_SOCKET;
use sidekicks_platforms::wsl::LaunchPolicy;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::daemon_stop::DaemonStopIntent;
use sidekicks_provider::service_log::{RunningServiceLog, provider_service_log_file_of_key};
use sidekicks_std::mutex_lock::lock;
use tokio::time::Instant;

use crate::DESCRIPTOR;
use crate::account::{CODEX_EPHEMERAL_CREDENTIAL_STORE, CODEX_FILE_CREDENTIAL_STORE};
use crate::mcp::inspection::CodexMcpObservations;
use crate::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::service::record::recorded_home_keys;
use crate::service::registry::personal_folder::stored_turns::StoredTurnWaits;
use crate::service::registry::replacement::PendingReplacement;
use crate::service::registry::retire::retire_service;
use crate::service::registry::transient::SharedTransients;
use crate::service::socket_link::{SocketLinkMove, prepare_socket_link};
use crate::service::start_lock::take_codex_start_lock;
use crate::service::supervisor::own_record::prepare_record_replacement;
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
mod home;
mod replacement;
mod retire;
pub(super) use retire::AccountAdmissions;
mod scratch;
pub(crate) use distribution::{PurgeSelection, personal_folder};
mod kept_joins;
pub(crate) mod personal_folder;
pub(crate) mod steps;
pub(crate) mod terminal_sessions;
mod transient;

/// The folder under a Codex home that holds its control sockets.
const CODEX_CONTROL_SOCKET_FOLDER: &str = "app-server-control";

/// The home's own control socket's name in that folder.
const CODEX_HOME_SOCKET_NAME: &str = "app-server-control.sock";

/// The parent of each capability probe's private home under the daemon's data folder.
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
    ) -> BoxFuture<'call, Result<(ProviderAccountFolders, CodexHomeKind), DriverError>>;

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
    // A listing spans multiple places. A new or replaced service invalidates that set.
    terminal_membership: tokio::sync::watch::Sender<()>,
    terminal_changes:
        Arc<sidekicks_std::keyed_lock::KeyedLock<Option<sidekicks_contracts::place::WslPlace>>>,
}

#[derive(Default)]
struct RegisteredServices {
    by_home: HashMap<PathBuf, Arc<CodexService>>,
    // Services starting beside an original, including any still retiring after a failed swap.
    replacing: HashMap<CodexServiceId, Arc<CodexService>>,
    // Services that left their home and are ending, so a shutdown meanwhile stops them too: those a
    // planned restart took over from until they are retired, and the one the switch-off stops.
    replaced: Vec<Arc<CodexService>>,
    // A lookup may only publish while its account still permits admission.
    admissions: Arc<AccountAdmissions>,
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

impl RegisteredServices {
    // A replacement can hold a relay or log before publication or while draining.
    fn lasting(&self) -> impl Iterator<Item = &Arc<CodexService>> {
        self.by_home
            .values()
            .chain(self.replacing.values())
            .chain(&self.replaced)
    }
}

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
        let services = RegisteredServices {
            admissions: Arc::clone(&dependencies.switching.admissions),
            ..RegisteredServices::default()
        };
        Self {
            homes,
            dependencies,
            mcp_observations: CodexMcpObservations::default(),
            services: Arc::new(Mutex::new(services)),
            stored_turn_waits: Mutex::default(),
            terminal_membership: tokio::sync::watch::Sender::new(()),
            terminal_changes: Arc::new(sidekicks_std::keyed_lock::KeyedLock::new()),
        }
    }

    /// The person's own Codex folder, the one home the terminal service runs on.
    pub(crate) fn personal_home(&self) -> PathBuf {
        self.homes.terminal_reach_home().codex_home
    }

    /// The same login changes that can redirect a running account's next launch.
    pub(crate) fn personal_login(&self) -> Option<sidekicks_platforms::LoginEnvironment> {
        self.dependencies.personal_home.login()
    }

    /// Every service the registry holds, the replaced ones left out.
    pub(crate) fn services(&self) -> Vec<Arc<CodexService>> {
        self.lock().by_home.values().cloned().collect()
    }

    /// All lasting services, including the previous and next owners during a move.
    pub(crate) fn lasting_services(&self) -> Vec<Arc<CodexService>> {
        self.lock().lasting().cloned().collect()
    }

    /// Wait until an earlier login cannot still publish the key we are
    /// replacing. Later starts read the new sealed key. Never wait for a
    /// connection or a model request while holding the writer.
    pub(crate) async fn services_to_rekey(
        &self,
        account: &ProviderAccountId,
    ) -> Vec<Arc<CodexService>> {
        let _settled = self
            .dependencies
            .switching
            .handing
            .write(account.clone())
            .await;
        // Custody has committed the replacement. Retire the old identity once
        // before any service can acknowledge the new key.
        self.dependencies.switching.admissions.signing_in(account);
        let services = self.account_services(account);
        for service in &services {
            service
                .dependencies()
                .switching
                .block_previous_key(service, account);
        }
        services
    }

    /// Services with an in-memory sign-in for this account, including every place's switching
    /// service. The latter checks its carried account under the lock that hands it a new login.
    pub(crate) fn account_services(&self, account: &ProviderAccountId) -> Vec<Arc<CodexService>> {
        let services = self.lock();
        services
            .by_home
            .values()
            .chain(&services.transient)
            .chain(services.replacing.values())
            .chain(&services.replaced)
            .filter(|service| {
                service.home().provider_account_id() == Some(account)
                    || service.home().kind == CodexHomeKind::Switching
            })
            .cloned()
            .collect()
    }

    /// Hold a new conversation on the current service through attachment.
    /// Refuse a late start that selected an old service or would split a lead
    /// and independent agent between two generations during their transfer.
    pub(crate) fn enroll(
        &self,
        service: &Arc<CodexService>,
        session: SessionId,
    ) -> Result<tokio::sync::OwnedRwLockReadGuard<()>, CodexError> {
        let changed = |cause| CodexError::Transport {
            detail: "The Codex conversation is changing services.".to_owned(),
            cause,
        };
        let held = Arc::clone(&service.enrollment)
            .try_read_owned()
            .map_err(|error| changed(Some(Box::new(error))))?;
        let home = &service.home().codex_home;
        let earlier: Vec<_> = {
            let services = self.lock();
            if !services
                .by_home
                .get(home)
                .is_some_and(|old| Arc::ptr_eq(old, service))
            {
                return Err(changed(None));
            }
            services
                .replaced
                .iter()
                .filter(|prior| prior.home().codex_home == *home)
                .cloned()
                .collect()
        };
        if earlier.into_iter().any(|prior| {
            prior
                .attached_sessions()
                .into_iter()
                .chain(prior.attached_agents())
                .any(|inbound| inbound.session_id() == session)
        }) {
            return Err(changed(None));
        }
        Ok(held)
    }

    /// The service the registry holds as `codex_home`'s, a replaced one left out; `None` when none
    /// is.
    pub(crate) fn home_service(&self, codex_home: &Path) -> Option<Arc<CodexService>> {
        self.lock().by_home.get(codex_home).cloned()
    }

    /// A promotion can unblock conversations still on an earlier predecessor. Only the
    /// current owner can schedule moves, and withdrawal takes precedence over a promotion.
    pub(crate) fn transfer_sources(&self, promoted: &CodexService) -> Vec<Arc<CodexService>> {
        let services = self.lock();
        let home = promoted.home();
        if !services.may_replace(promoted, true)
            || services
                .check_admission(home.provider_account_id(), &home.codex_home)
                .is_err()
        {
            return Vec::new();
        }
        services
            .replaced
            .iter()
            .filter(|prior| prior.home() == home)
            .cloned()
            .collect()
    }

    /// Only a promoted service can inherit an account conversation. A home reopened after
    /// withdrawal has no claim on a conversation from the prior registration.
    pub(crate) fn transfer_target(
        &self,
        from: &Arc<CodexService>,
        account: &ProviderAccountId,
    ) -> Option<Arc<CodexService>> {
        let services = self.lock();
        let home = &from.home().codex_home;
        services.check_admission(Some(account), home).ok()?;
        let current = services.by_home.get(home)?;
        (current.home() == from.home()
            && !Arc::ptr_eq(current, from)
            && services
                .replaced
                .iter()
                .any(|prior| Arc::ptr_eq(prior, from)))
        .then(|| Arc::clone(current))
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
        replacement.inherit_launch_folders(service)?;
        let _pending = PendingReplacement::begin(self, service, &replacement, is_beside)?;
        // The terminals joined to the home move with it. Keep the original's listing clock.
        replacement
            .terminal_conversations()
            .take_listing_from(service.terminal_conversations());
        // Native account processes load the home's credentials at launch. Exclude
        // logins on the original from that read through promotion. Other services
        // can still start beside an opening conversation.
        let start = async {
            let enrollment = Arc::clone(&service.enrollment).write_owned();
            let startup = async {
                if home.provider_account_id().is_some() {
                    service
                        .verify_launch_folders(LaunchPolicy::AllowBoot)
                        .await?;
                }
                replacement
                    .ensure_started(self.dependencies.startup_timeout)
                    .await
            };
            if guest.is_none() && matches!(home.kind, CodexHomeKind::Account(_)) {
                let held = enrollment.await;
                startup.await?;
                Ok::<_, CodexError>(held)
            } else {
                startup.await?;
                Ok(enrollment.await)
            }
        };
        // Neither the registry nor a login reservation is held while waiting.
        let enrollment = tokio::select! {
            biased;
            () = service.when_shut_down(), if is_beside => return Err(CodexError::Transport {
                detail: "The Codex service stopped before replacement.".to_owned(),
                cause: None,
            }),
            () = replacement.when_shut_down() => return Err(CodexError::Transport {
                detail: "The replacement Codex service stopped.".to_owned(),
                cause: None,
            }),
            held = start => held?,
        };
        let mark = if !is_terminal && guest.is_none() {
            prepare_record_replacement(service).await?
        } else {
            None
        };
        let account = replacement.provider_account_id();
        let dial = replacement.connection()?;
        let admission = match &account {
            Some(id) => Some(
                replacement
                    .dependencies()
                    .switching
                    .reserve_login(id)
                    .await?,
            ),
            None => None,
        };
        let payer = account
            .as_ref()
            .map(|id| replacement.hold_payer(id, &dial))
            .transpose()?;
        // Enrollment, the original's record and login admission can each wait
        // past a directory replacement. Check the inherited selection again.
        let folders = if home.provider_account_id().is_some() {
            Some(
                replacement
                    .verify_launch_folders(LaunchPolicy::RunningOnly)
                    .await?,
            )
        } else {
            None
        };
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
            let publish = move || {
                let _enrollment = enrollment;
                let _payer = payer;
                let mut services = lock(&services);
                if cancel.is_cancelled()
                    || (is_beside && original.is_shut_down())
                    || next.is_shut_down()
                    || next.personal_home_changed()
                    || !services.may_replace(&original, is_beside)
                    || !services.replacing.contains_key(&next.id())
                    || services
                        .check_admission(
                            next.provider_account_id().as_ref(),
                            &next.home().codex_home,
                        )
                        .is_err()
                    || match &account {
                        Some(account) => !next.serves_account_on(account, &dial),
                        None => next.uses_handed_login() || !next.is_current_connection(&dial),
                    }
                {
                    return Err(io::Error::other("the Codex folder's service changed"));
                }
                if let Some(mark) = mark {
                    mark(&original)?;
                }
                if let Some(change) = change {
                    change.apply(&cancel)?;
                    next.set_holds_home_link(true);
                }
                services.replacing.remove(&next.id());
                services.by_home.insert(home.codex_home, next);
                original.set_holds_home_link(false);
                if is_beside {
                    original.mark_replaced();
                    services.replaced.push(original);
                }
                Ok(())
            };
            // A guest has no native record or link to move. Publish immediately
            // after its check. Native entries must still match on the disk worker.
            if guest.is_some() {
                publish()
            } else {
                tokio::task::spawn_blocking(move || {
                    if let Some(folders) = folders {
                        folders.verify_entry()?;
                    }
                    publish()
                })
                .await?
            }
        };
        if let Err(error) = swap.await {
            return Err(CodexError::Transport {
                detail: "The Codex folder could not switch to its second service.".to_owned(),
                cause: Some(Box::new(error)),
            });
        }
        if is_terminal_reach_home(replacement.home()) {
            self.terminal_membership.send_replace(());
        }
        drop(admission);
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
        let (services, unpublished): (Vec<Arc<CodexService>>, HashSet<_>) = {
            let mut services = self.lock();
            services.is_shutting_down = true;
            let replacing = std::mem::take(&mut services.replacing);
            let unpublished = replacing
                .values()
                .filter(|service| service.socket_path() != service.home_socket_path())
                .map(|service| service.id())
                .collect();
            let replaced = std::mem::take(&mut services.replaced);
            // Retain each transient and its folders until its own stop is confirmed.
            let all = services
                .by_home
                .values()
                .cloned()
                .chain(replacing.into_values())
                .chain(replaced)
                .chain(services.transient.iter().cloned())
                .collect();
            (all, unpublished)
        };
        // Wake receipts waiting for a terminal whose service is currently absent.
        self.terminal_membership.send_replace(());
        // Only after closing admission can a retirement safely leave its marked drain.
        self.dependencies.drains.call_off();
        let live_stops = join_all(services.iter().map(|service| {
            let end = if unpublished.contains(&service.id()) {
                DaemonStopIntent::Stop
            } else {
                intent
            };
            async move {
                if service.shutdown(end, deadline).await.is_ok()
                    && service.kind() == CodexServiceKind::Transient
                {
                    self.finish_transient_shutdown(service);
                }
            }
        }));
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

    /// Lists logs still in use, including replacements, stopping services and former launches
    /// with records. Blocks and fails if shutdown or a listing error prevents a complete list.
    pub(crate) fn running_service_log_files(&self) -> io::Result<Vec<RunningServiceLog>> {
        let mut files: Vec<RunningServiceLog> = {
            let services = self.lock();
            // Shutdown takes the replacements out of the registry before they stop.
            if services.is_shutting_down {
                return Err(io::ErrorKind::Interrupted.into());
            }
            services
                .lasting()
                .filter_map(|service| service.active_log_file())
                .collect()
        };
        files.extend(
            recorded_home_keys(&self.dependencies.data_folder)?
                .iter()
                .map(|home_key| {
                    RunningServiceLog::recorded(provider_service_log_file_of_key(
                        &self.dependencies.logs_folder,
                        &DESCRIPTOR.provider_id(),
                        home_key,
                    ))
                }),
        );
        // Multiple launches may still hold the same name. Keep each one's
        // selection so a different file cannot inherit its right to be cut.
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
    ) -> BoxFuture<'call, Result<(ProviderAccountFolders, CodexHomeKind), DriverError>> {
        let home = self.0.clone();
        Box::pin(async move {
            let folder = &home.codex_home;
            let selected = ProviderAccountFolders::existing(folder, folder)
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
            Ok((selected, home.kind))
        })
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
