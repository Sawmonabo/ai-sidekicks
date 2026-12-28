//! The service on an account home the app manages, or on the switching home: a lasting service
//! kept in its record, so a daemon restart leaves it running with every turn it runs and the next
//! start joins that same process again. A build move starts a second service beside the first on
//! a socket of its own and marks the first's record replaced, so a daemon restarted before the
//! first is retired joins the second and drains the first, launching no third. With none to join,
//! a fresh one is launched on the home's socket, or beside it while a draining service still holds
//! that socket.

use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::service_log::provider_home_key;
use sidekicks_provider::spawned_version::{
    ResolvedProviderExecutable, SpawnedProviderVersionReading,
};
use tokio_util::sync::CancellationToken;

use crate::app_server_protocol::ENVIRONMENT_ADD_METHOD;
use crate::exec_relay::compose_codex_executor_arguments;
use crate::privacy::LaunchSettings;
use crate::service::home::{CodexHomeKind, CodexServiceKind};
use crate::service::process::{LaunchFolders, PersonalLaunchCheck, ServiceLaunchCheck};
use crate::service::record::LockedServiceRecord;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::own_record::{retire_last_process_record, socket_record_file};
use crate::service::supervisor::start::kept_records::{
    KeptRecordsOutcome, find_joinable, join_one_drain_others, lock_record, read_kept_records,
    read_record, sort_kept_records,
};
use crate::service::supervisor::start::lasting_launch::{
    LaunchedLastingService, launch_lasting_service, name_lasting_log_file,
};
use crate::service::supervisor::start::{
    StartFailure, StartedService, compose_codex_native_launch, compose_exec_relay, compose_launch,
    hand_api_key, join_former_service, name_beside, read_codex_loaded_threads, start_failed,
    start_own_child_service, start_stood_down, while_starting,
};
use crate::session::errors::CodexError;
use crate::thread::view::{CodexThreadStatus, request_thread_reading};
use crate::transport::connection::CodexAppServerConnection;

impl CodexService {
    /// Bind the original account and database before publication. A shared caller must
    /// bring the same selection even if the directory names have not changed.
    pub(in crate::service) fn bind_account_folders(
        &self,
        folders: Arc<ProviderAccountFolders>,
        sqlite: Option<&ReadFolder>,
    ) -> Result<(), CodexError> {
        let home = self.home();
        let selected = match &self.dependencies().guest {
            Some(guest) if sqlite.is_none() => guest
                .account
                .as_ref()
                .is_some_and(|account| guest.host_path(&account.local) == home.codex_home),
            _ => folders.configuration_folder == home.codex_home,
        };
        if !selected
            || home.provider_account_id().is_none()
            || self.uses_mounted_home() != sqlite.is_some()
            || folders.identity.is_none()
        {
            return Err(super::start_stood_down().error);
        }
        self.bind_folders(LaunchFolders::Account(
            folders,
            sqlite.map(ReadFolder::selection),
        ))
    }

    /// Bind a temporary home without transferring the holder's cleanup responsibility.
    pub(in crate::service) fn bind_read_folder(
        &self,
        folder: &ReadFolder,
    ) -> Result<(), CodexError> {
        let selected = folder.selection();
        if selected.host_path() != self.home().codex_home {
            return Err(super::start_stood_down().error);
        }
        self.bind_folders(LaunchFolders::Read(selected))
    }

    /// Refuse a second caller that selected different entries for this service.
    pub(in crate::service) fn bind_folders(
        &self,
        folders: LaunchFolders,
    ) -> Result<(), CodexError> {
        if let Err(other) = self.launch_folders.set(folders)
            && self.launch_folders.get() != Some(&other)
        {
            return Err(super::start_stood_down().error);
        }
        Ok(())
    }

    /// A replacement gets the same directories but uses its own admission and withdrawal.
    pub(in crate::service) fn inherit_launch_folders(
        &self,
        prior: &Self,
    ) -> Result<(), CodexError> {
        if let Some(folders) = prior.launch_folders.get() {
            self.bind_folders(folders.clone())?;
        }
        Ok(())
    }

    /// The same evidence stays bound across starts and shared reads.
    pub(crate) fn launch_check(&self) -> Option<ServiceLaunchCheck> {
        Some(self.launch_check_for(self.launch_folders.get()?.clone()))
    }

    /// A service's own child and a separate calibration both stop accepting launches
    /// when this service is withdrawn. Each keeps the folders selected for that launch.
    pub(crate) fn launch_check_for(&self, folders: LaunchFolders) -> ServiceLaunchCheck {
        ServiceLaunchCheck {
            folders,
            withdrawing: self.dependencies().switching.withdrawing.clone(),
            admission: None,
        }
    }
}

/// Readies the executor and the owned or rejoined service. No conversation is
/// admitted before the relay and any required login are confirmed. Cancellation
/// leaves the dispatched service with its supervisor for teardown.
pub(super) async fn start_relayed_service(
    service: &Arc<CodexService>,
    launch: u64,
    cancel: &CancellationToken,
    executable: &ResolvedProviderExecutable,
    settings: &LaunchSettings,
    selected: Option<&ProviderAccountId>,
) -> Result<StartedService, StartFailure> {
    let relay = service.exec_relay_or_insert_with(|| compose_exec_relay(service));
    let dependencies = service.dependencies();
    let deadline = tokio::time::Instant::now() + dependencies.startup_timeout;
    let executor_launch = while_starting(cancel, deadline, async {
        let arguments = compose_codex_executor_arguments(if executable.guest.is_some() {
            &CodexHomeKind::Switching
        } else {
            &service.home().kind
        });
        let mut native =
            compose_codex_native_launch(&dependencies.data_folder, executable, arguments).await?;
        native.launch.check = service.launch_check();
        native.launch.personal = PersonalLaunchCheck::native(
            &dependencies.personal_home,
            service.launch_personal_home(),
        );
        native.launch.cancel = Some(cancel.clone());
        Ok(native.launch)
    })
    .await?;
    let environment = {
        let starting = std::pin::pin!(relay.start(executor_launch));
        if executable.guest.is_some() {
            while_starting(cancel, deadline, async { Ok(starting.await?) }).await?
        } else {
            // A native executor already handed to the spawner must retain its owner.
            starting.await?
        }
    };
    if cancel.is_cancelled() {
        return Err(start_stood_down());
    }
    let started = if executable.guest.is_some() {
        start_own_child_service(service, launch, cancel, executable, settings, None).await?
    } else {
        start_account_home_service(service, launch, cancel, executable, settings).await?
    };
    let deadline = tokio::time::Instant::now() + dependencies.startup_timeout;
    let hands_login = service.uses_handed_login();
    let needs_hand = hands_login || matches!(service.home().kind, CodexHomeKind::ApiKeyAccount(_));
    let retained = started
        .earlier_record_file
        .as_ref()
        .is_some_and(|prior| prior.is_joining());
    let ready = async {
        // A retained conversation may still have an answer in flight. A new
        // credential invalidates it even if it identifies the same account.
        if retained {
            service.lock_routing().rate_limits.threads.retained();
            if needs_hand {
                require_idle_login(service, &started.connection, deadline).await?;
            }
        }
        let connection = &started.connection;
        connection
            .request(ENVIRONMENT_ADD_METHOD, &environment)
            .await?;
        if cancel.is_cancelled() {
            return Err(start_stood_down());
        }
        if hands_login {
            dependencies
                .switching
                .hand_at_start(service, connection, selected)
                .await?;
        } else if let CodexHomeKind::ApiKeyAccount(account) = &service.home().kind {
            hand_api_key(service, connection, account).await?;
        }
        Ok(())
    };
    let ready_result = while_starting(cancel, deadline, std::pin::pin!(ready)).await;
    match ready_result {
        Ok(()) => Ok(started),
        Err(mut failure) => {
            failure.process = started.process.map(Box::new);
            failure.earlier_record_file = started.earlier_record_file;
            Err(failure)
        }
    }
}

// A failed or ambiguous reading cannot authorize a login on a retained service.
async fn require_idle_login(
    service: &CodexService,
    connection: &CodexAppServerConnection,
    deadline: tokio::time::Instant,
) -> Result<(), CodexError> {
    let revision = service.lock_routing().rate_limits.threads.revision();
    let loaded = read_codex_loaded_threads(connection, None).await?;
    service
        .lock_routing()
        .rate_limits
        .threads
        .listed(revision, &loaded);
    for id in loaded {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let reading = request_thread_reading(connection, &id, remaining).await?;
        if !reading.is_some_and(|thread| {
            thread.id.as_deref() == Some(id.as_str())
                && matches!(
                    thread.status,
                    Some(
                        CodexThreadStatus::NotLoaded
                            | CodexThreadStatus::Idle
                            | CodexThreadStatus::SystemError
                    )
                )
        }) {
            return Err(CodexError::Transport {
                detail: "Codex could not confirm the retained conversation was idle.".to_owned(),
                cause: None,
            });
        }
    }
    Ok(())
}

// Start or join one account service under its home record lock.
async fn start_account_home_service(
    service: &Arc<CodexService>,
    launch: u64,
    cancel: &CancellationToken,
    executable: &ResolvedProviderExecutable,
    settings: &LaunchSettings,
) -> Result<StartedService, StartFailure> {
    let deadline = tokio::time::Instant::now() + service.dependencies().startup_timeout;
    let (locked, settled) = while_starting(cancel, deadline, async {
        let record_file = socket_record_file(service, service.socket_path())
            .await
            .map_err(|error| {
                start_failed("The Codex service's record could not be named.", error)
            })?;
        let locked = lock_record(record_file).await?;
        let settled = settle_account_records(service, &locked, settings, deadline).await?;
        Ok((locked, settled))
    })
    .await?;
    let (socket, locked) = match settled {
        KeptRecordsOutcome::Join {
            lasting,
            telemetry,
            joining,
            physical_socket,
        } => {
            return join_former_service(
                service,
                CodexServiceKind::Account,
                launch,
                cancel,
                executable,
                *lasting,
                telemetry,
                joining,
                physical_socket,
            )
            .await;
        }
        KeptRecordsOutcome::LaunchOnHome => (service.socket_path().to_owned(), locked),
        KeptRecordsOutcome::LaunchBeside => {
            while_starting(cancel, deadline, name_beside(service, &locked)).await?
        }
    };
    let (process_launch, log_file) = while_starting(cancel, deadline, async {
        let process_launch = compose_launch(
            service,
            executable,
            settings,
            service.launch_config_overrides(),
            &socket,
        )
        .await?;
        Ok((process_launch, name_lasting_log_file(service).await?))
    })
    .await?;
    let LaunchedLastingService {
        process,
        connection,
        report,
        physical_socket,
        earlier_record_file,
    } = launch_lasting_service(
        service,
        launch,
        cancel,
        process_launch,
        &log_file,
        &locked,
        &socket,
    )
    .await?;
    Ok(StartedService {
        credential: None,
        target: executable
            .selection
            .as_ref()
            .map(|selected| Arc::clone(&selected.target)),
        kind: CodexServiceKind::Account,
        process: Some(process),
        connection,
        version: SpawnedProviderVersionReading::new(&executable.resolved_executable_path, report),
        physical_socket,
        terminal: super::TerminalVerification::default(),
        telemetry_moved: false,
        earlier_record_file: Some(Box::new(earlier_record_file)),
    })
}

// Settles the records the start reads under its hold `locked` of its own socket's record. The
// first start of the home's own service reads every record of the home, so a daemon restarted in
// the middle of a build move finds the second service; a later start, and every start of a second
// service on a socket of its own, reads only its own record and the one its last process was kept
// in, so it never joins the other service the daemon itself runs on the home. A record that does
// not read is settled, and the service it still names drains; a record whose service ended is
// retired; the running service a start may join is joined, the own record's first, and every
// other running one drains. With none joined, a running service on the own
// socket keeps holding it while it drains, so the launch goes beside it. Fails as a record's read,
// re-pin, retire or drain fails.
async fn settle_account_records(
    service: &CodexService,
    locked: &Arc<LockedServiceRecord>,
    settings: &LaunchSettings,
    deadline: tokio::time::Instant,
) -> Result<KeptRecordsOutcome, StartFailure> {
    let kept = if service.socket.is_home_socket() && service.physical_socket().is_none() {
        read_kept_records(locked).await?
    } else {
        retire_last_process_record(service, locked).await?;
        read_record(locked)
            .await?
            .map(|record| (Arc::clone(locked), Ok(Some(record))))
            .into_iter()
            .collect()
    };
    let (running, _ended_services) = sort_kept_records(kept, service.socket_path()).await?;
    // A rejoin cannot replace command-line privacy switches. Let the previous process
    // drain its active turns and launch beside it if it still owns the socket.
    let personal = provider_home_key(&service.launch_personal_home());
    let joined = find_joinable(&running, locked.file()).filter(|(index, _)| {
        let record = &running[*index].record;
        record.personal_home_key.as_ref() == Some(&personal)
            && record.restrictions == settings.restrictions
    });
    // A retained service can still be capturing instructions for a turn
    // after a daemon restart. Its socket need not be the one we will use.
    let previous: Vec<_> = running
        .iter()
        .filter(|prior| prior.record.personal_home_key.as_ref() != Some(&personal))
        .map(|prior| prior.record.process.clone())
        .collect();
    if let Some((index, _)) = &joined {
        service.remember_sqlite(running[*index].record.sqlite.clone());
    }
    let (join, drained) = join_one_drain_others(service, running, joined).await?;
    let mut holds_own_socket = false;
    for prior in drained {
        if previous.contains(&prior.process) {
            prior.settle(locked, deadline).await?;
        } else if prior.record_file == *locked.file() {
            holds_own_socket = true;
        }
    }
    Ok(match join {
        Some(join) => {
            // A drain can outlast the settings decision. Check the selected
            // account and its config file before initializing this connection.
            settings.verify(service).await?;
            crate::plugins::accounts::rejoin(service, settings).await?;
            join
        }
        None if holds_own_socket => KeptRecordsOutcome::LaunchBeside,
        None => KeptRecordsOutcome::LaunchOnHome,
    })
}
