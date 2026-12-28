//! The service selected by the desktop helper. All lifecycle operations recheck the same
//! private folder identity before opening a file or connecting to a socket.

use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};

use napi::Env;
use napi::bindgen_prelude::{AsyncBlock, AsyncBlockBuilder};
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi_derive::napi;
use serde_json::Value;
use sidekicks_client::daemon_connection::handshake_wait::{HandshakeWaitEnd, wait_for_handshake};
use sidekicks_client::daemon_connection::{
    DaemonConnection, DaemonEndpoint, HANDSHAKE_DEADLINE, ScheduledStart,
};
use sidekicks_client::daemon_ending::{
    self, DaemonEnd, DaemonEndingError, DaemonEndingTerms, DaemonEndingVerb,
};
use sidekicks_client::error::ClientError;
use sidekicks_client::service_status::{
    hold_stopped_data_folder, is_data_folder_held, observe_manual_stop, read_service_status,
    record_login_consent,
};
use sidekicks_client::service_update::{StoppedService, hold_stopped};
use sidekicks_contracts::daemon::data::DAEMON_DATA_FOLDER_NAME;
use sidekicks_contracts::daemon::recovery::DaemonRepairingDetails;
use sidekicks_contracts::jsonrpc::message::JsonRpcError;
use sidekicks_contracts::release_manifest::ReleaseVersion;
use sidekicks_platforms::service::{
    PackagedUpdate, packaged_service_update, scheduled_service, while_signed_out, withdraw_banner,
};
use sidekicks_platforms::{
    DaemonInstance as Instance, LoginAgentSelection, LoginService, ServiceOwner,
    SystemServiceOwner, service_registration,
};
use sidekicks_std::mutex_lock::lock;

use super::{
    ConnectOutcome, DaemonEnded, DaemonEndingOutcome, DaemonEndingRequest, child_ended,
    connect_failed, connect_refused, connected, ending_error, ending_outcome, wire_value,
};

/// One step in main's serialized registration of the installed login agent.
#[napi(string_enum = "camelCase")]
pub enum LoginAgentAction {
    /// Hold the account across Electron's synchronous registration calls.
    Inspect,
    /// Verify ownership without polling Login Items during a retry.
    Prepare,
    /// Retire a verified command-line list before registering the app's.
    Retire,
    /// Record that the person turned off the login agent.
    Denied,
    /// Clear only a former login refusal.
    Allowed,
    /// Start the registered agent, without forcing a restart.
    Start,
    /// Release the account for command-line changes.
    Release,
}

/// Instructions for a desktop managed by its external installer.
#[napi(object, object_from_js = false)]
pub struct InstallerUpdate {
    /// Present only when the package manager has a known update command.
    pub command: Option<String>,
}

// Keep the exact list inspected by main across consent and launch checks.
struct LoginAgentHold {
    _guard: std::fs::File,
    selected: Option<LoginAgentSelection>,
}

/// One daemon selected for the lifetime of the helper, including status reads and restarts.
#[napi]
pub struct DaemonInstance {
    instance: Result<Instance, String>,
    scheduled_start: Mutex<ScheduledStart>,
    registration: Arc<Mutex<Option<LoginAgentHold>>>,
    stopped: Mutex<Option<StoppedService>>,
}

#[napi]
impl DaemonInstance {
    /// Pins the identity of a supplied private home. A refusal stays with this helper so that
    /// every operation reports it and none can fall through to the account's daemon.
    #[napi(constructor, catch_unwind)]
    pub fn new(isolated_home: Option<String>, desktop_version: Option<String>) -> Self {
        let mut instance = match isolated_home.map(std::path::PathBuf::from) {
            Some(home) => Instance::isolated(&home).map_err(|error| error.to_string()),
            None => Ok(Instance::Account),
        };
        let mut start = ScheduledStart::default();
        if let Some(version) = desktop_version {
            match ReleaseVersion::new(version) {
                Some(release) => start = ScheduledStart::for_desktop(release),
                None => instance = Err("The desktop release version is invalid.".to_owned()),
            }
        }
        Self {
            instance,
            scheduled_start: Mutex::new(start),
            registration: Arc::default(),
            stopped: Mutex::default(),
        }
    }

    /// Connects to this instance, passing connection changes to `on_state`. An isolated
    /// instance always presents its token, even on systems that admit signed apps without one.
    #[napi(catch_unwind)]
    pub fn connect(
        &self,
        env: Env,
        presents_token: bool,
        on_state: ThreadsafeFunction<Value, (), Value, napi::Status, false>,
        last_stop: Option<String>,
    ) -> napi::Result<AsyncBlock<ConnectOutcome>> {
        self.open(&env, presents_token, on_state, None, last_stop)
    }

    /// Waits for a starting daemon's handshake, doubling pauses from 50 ms to 1 s while no
    /// socket answers or no token is written. Each repair answer sends `DaemonRepairingDetails`
    /// to `on_repairing` and extends the deadline. Both this wait and [`Self::connect`] verify
    /// the responder until a scheduled start succeeds.
    #[napi(catch_unwind)]
    pub fn wait_for_daemon(
        &self,
        env: Env,
        presents_token: bool,
        on_state: ThreadsafeFunction<Value, (), Value, napi::Status, false>,
        on_repairing: ThreadsafeFunction<Value, (), Value, napi::Status, false>,
        last_stop: Option<String>,
    ) -> napi::Result<AsyncBlock<ConnectOutcome>> {
        self.open(
            &env,
            presents_token,
            on_state,
            Some(on_repairing),
            last_stop,
        )
    }

    /// Invalidates a pending handshake and prevents stale retries from claiming a later start.
    #[napi(catch_unwind)]
    pub fn cancel_link(&self) {
        lock(&self.scheduled_start).close_link();
    }

    fn start_attempt(&self, last_stop: Option<String>) -> ScheduledStart {
        let mut start = lock(&self.scheduled_start).clone();
        if let (Ok(instance), Some(last_stop)) = (&self.instance, last_stop) {
            start.observe_manual_stop(instance.clone(), last_stop);
        }
        start
    }

    fn open(
        &self,
        env: &Env,
        presents_token: bool,
        on_state: ThreadsafeFunction<Value, (), Value, napi::Status, false>,
        on_repairing: Option<ThreadsafeFunction<Value, (), Value, napi::Status, false>>,
        last_stop: Option<String>,
    ) -> napi::Result<AsyncBlock<ConnectOutcome>> {
        // Capture the lifetime on the helper's thread. Its close can precede the
        // first poll of this operation on the runtime.
        let start = self.start_attempt(last_stop);
        let instance = self.instance.clone();
        AsyncBlockBuilder::new(async move {
            let cancel = start.cancellation();
            let endpoint = match Self::endpoint(&instance, presents_token) {
                Ok(endpoint) => endpoint.with_scheduled_start(&start),
                Err(error) => return Ok(connect_refused(error)),
            };
            let result = if let Some(on_repairing) = on_repairing {
                let repairing = move |details: DaemonRepairingDetails| {
                    let details =
                        serde_json::to_value(details).expect("a repair's count writes as JSON");
                    let _status =
                        on_repairing.call(details, ThreadsafeFunctionCallMode::NonBlocking);
                };
                match wait_for_handshake(
                    endpoint,
                    HANDSHAKE_DEADLINE,
                    repairing,
                    cancel.cancelled(),
                )
                .await
                {
                    Ok(HandshakeWaitEnd::Connected(connection)) => Ok(connection),
                    Ok(HandshakeWaitEnd::Ended(())) => Err(ClientError::Canceled),
                    Err(error) => Err(error),
                }
            } else {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(ClientError::Canceled),
                    outcome = DaemonConnection::connect(endpoint) => outcome,
                }
            };
            Ok(match result {
                Ok(connection) => connected(connection, on_state),
                Err(error) => connect_failed(&error),
            })
        })
        .build(env)
    }

    /// Ends the daemon through the shared client. It flushes, sends `request`, waits for the
    /// drain bound, then sends the terminate signal and kills after the grace period. The
    /// handshake presents the token as `connect` does. Returns the outcome or a wire error.
    #[napi]
    pub async fn end_daemon(
        &self,
        request: DaemonEndingRequest,
        presents_token: bool,
        selected_json: Option<String>,
    ) -> DaemonEndingOutcome {
        let verb = match request {
            DaemonEndingRequest::Stop => DaemonEndingVerb::Stop,
            DaemonEndingRequest::Restart => DaemonEndingVerb::Restart,
        };
        let selected = match selected_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
        {
            Ok(selection) => selection,
            Err(error) => {
                return ending_outcome(
                    Err(ending_error(&DaemonEndingError::Identity(error))),
                    None,
                );
            }
        };
        let ended = match Self::endpoint(&self.instance, presents_token) {
            Ok(endpoint) => daemon_ending::end_daemon(
                endpoint,
                verb,
                &DaemonEndingTerms {
                    selected,
                    ..DaemonEndingTerms::default()
                },
            )
            .await
            .map_err(|error| ending_error(&error)),
            Err(error) => Err(error),
        };
        let ending = match ended {
            Ok(ending) => ending,
            Err(error) => return ending_outcome(Err(error), None),
        };
        if verb == DaemonEndingVerb::Stop
            && matches!(self.instance, Ok(Instance::Account))
            && let Some(cancel) = scheduled_service().and_then(|schedule| schedule.cancel_restart)
            && let Err(error) = blocking(cancel).await
        {
            return ending_outcome(
                Err(wire_value(&JsonRpcError::internal(error.to_string()))),
                None,
            );
        }
        let end = match ending.end {
            DaemonEnd::NotRunning => DaemonEnded::NotRunning,
            DaemonEnd::StoppedWhileRepairing => DaemonEnded::StoppedWhileRepairing,
            DaemonEnd::Exited => DaemonEnded::Exited,
            DaemonEnd::Ended(end) => child_ended(end),
            DaemonEnd::ProcessNotFound => DaemonEnded::ProcessNotFound,
        };
        ending_outcome(Ok(end), ending.manual_stop)
    }

    /// Starts the account daemon unless its connection already returned. Answers false
    /// where the desktop owns a detached launch, including every isolated instance.
    #[napi(catch_unwind)]
    pub fn start_scheduled_service(
        &self,
        env: Env,
        program: String,
        last_stop: Option<String>,
    ) -> napi::Result<AsyncBlock<bool>> {
        let account = self.is_account()?;
        let start = self.start_attempt(last_stop);
        AsyncBlockBuilder::new(async move {
            if !account {
                return Ok(false);
            }
            start
                .start_if_disconnected(program.into())
                .await
                .map_err(|error| napi::Error::from_reason(error.to_string()))
        })
        .build(&env)
    }

    /// Keep the account stopped through a verified desktop restore. An exiting
    /// helper drops both holds even if main never gets to send the release.
    #[napi]
    pub async fn set_update_hold(&self, acquire: bool) -> napi::Result<()> {
        if !self.is_account()? {
            return Err(napi::Error::from_reason(
                "A private service cannot replace the installed app.",
            ));
        }
        let hold = if acquire {
            Some(blocking(hold_stopped).await?)
        } else {
            None
        };
        *lock(&self.stopped) = hold;
        Ok(())
    }

    /// Read the account registration and coordinate a change with the command
    /// line. Never act on an isolated instance, or resume a change after this
    /// helper exits. Only the signed app can register its bundled agent.
    #[napi]
    pub async fn login_agent(
        &self,
        action: LoginAgentAction,
        previous: Option<String>,
    ) -> napi::Result<Value> {
        if !self.is_account()? {
            return Err(napi::Error::from_reason(
                "A private service has no login agent.",
            ));
        }
        let hold = Arc::clone(&self.registration);
        blocking(move || {
            let registration = service_registration().ok_or(io::ErrorKind::Unsupported)?;
            let mut held = lock(&hold);
            let data_folder = || {
                registration
                    .account_home()
                    .map(|home| home.join(DAEMON_DATA_FOLDER_NAME))
                    .map_err(io::Error::other)
            };
            let installed = || -> io::Result<bool> {
                Ok(matches!(
                    registration
                        .system_service_owner(None)
                        .map_err(io::Error::other)?,
                    SystemServiceOwner::ThisAccount | SystemServiceOwner::ThisAccountOtherProgram
                ))
            };
            match action {
                LoginAgentAction::Release => {
                    *held = None;
                    return Ok(Value::Null);
                }
                LoginAgentAction::Inspect | LoginAgentAction::Prepare => {
                    if held.is_some() {
                        return Err(io::ErrorKind::WouldBlock.into());
                    }
                    let guard = registration.hold_registration(true)?;
                    let service = if matches!(action, LoginAgentAction::Inspect) {
                        Some(registration.login_service()?)
                    } else {
                        if installed()? {
                            return Ok(Value::Null);
                        }
                        None
                    };
                    let command_line = registration.owner().map_err(io::Error::other)?
                        == ServiceOwner::CommandLine;
                    let disabled =
                        command_line && registration.is_turned_off().map_err(io::Error::other)?;
                    let loaded = registration.is_agent_loaded().map_err(io::Error::other)?;
                    let system = matches!(
                        service,
                        Some(LoginService::On | LoginService::TurnedOffInLoginItems)
                    );
                    let selected = (command_line && !disabled && !system)
                        .then(|| registration.select_login_agent())
                        .transpose()
                        .map_err(io::Error::other)?;
                    let running = is_data_folder_held(&data_folder()?)?;
                    *held = Some(LoginAgentHold {
                        _guard: guard,
                        selected,
                    });
                    return Ok(serde_json::json!({
                        "whileSignedOut": service,
                        "commandLine": command_line,
                        "disabled": disabled,
                        "loaded": loaded,
                        "running": running,
                    }));
                }
                _ if held.is_none() => return Err(io::ErrorKind::Interrupted.into()),
                LoginAgentAction::Allowed | LoginAgentAction::Denied => {
                    record_login_consent(
                        &Instance::Account.run_folder()?,
                        matches!(action, LoginAgentAction::Denied),
                    )?;
                }
                LoginAgentAction::Retire | LoginAgentAction::Start => {
                    let current = || -> io::Result<()> {
                        let run = Instance::Account.run_folder()?;
                        if previous.is_none()
                            || observe_manual_stop(&run, previous.as_deref())?.is_none()
                            || installed()?
                        {
                            return Err(io::ErrorKind::Interrupted.into());
                        }
                        Ok(())
                    };
                    if matches!(action, LoginAgentAction::Retire) {
                        let selected = held
                            .as_mut()
                            .and_then(|hold| hold.selected.take())
                            .ok_or(io::ErrorKind::Interrupted)?;
                        // A launch can race inspection. Exclude it through bootout and removal,
                        // then release the data folder before Electron registers the new agent.
                        let _stopped = hold_stopped_data_folder(&data_folder()?)?;
                        if registration.is_turned_off().map_err(io::Error::other)? {
                            return Err(io::ErrorKind::PermissionDenied.into());
                        }
                        current()?;
                        registration
                            .boot_out_agent(Some(&selected))
                            .map_err(io::Error::other)?;
                        selected.retire().map_err(io::Error::other)?;
                    } else {
                        if registration.owner().map_err(io::Error::other)? != ServiceOwner::App {
                            return Err(io::ErrorKind::NotFound.into());
                        }
                        current()?;
                        registration.kickstart().map_err(io::Error::other)?;
                    }
                }
            }
            Ok(Value::Null)
        })
        .await
    }

    /// Reads the scheduler's current signed-out setting, null for a private home or a system
    /// without this scheduler. A refusal reading the registration rejects the request.
    #[napi]
    pub async fn while_signed_out(&self) -> napi::Result<Value> {
        if !self.is_account()? {
            return Ok(Value::Null);
        }
        blocking(|| serde_json::to_value(while_signed_out()?).map_err(io::Error::other)).await
    }

    /// Removes this moment from the account's notification history. An isolated instance
    /// never touches that history.
    #[napi]
    pub async fn withdraw_banner(&self, moment_id: String, group_id: String) -> napi::Result<()> {
        if self.is_account()? {
            blocking(move || withdraw_banner(&moment_id, &group_id)).await?;
        }
        Ok(())
    }

    fn is_account(&self) -> napi::Result<bool> {
        self.instance
            .as_ref()
            .map(|instance| matches!(instance, Instance::Account))
            .map_err(|error| napi::Error::from_reason(error.clone()))
    }

    /// Return the launch baseline or null for a new Stop. Reject unsafe or unreadable files.
    #[napi]
    pub async fn read_manual_stop(&self, previous: Option<String>) -> napi::Result<Option<String>> {
        let instance = self.instance.clone().map_err(napi::Error::from_reason)?;
        blocking(move || observe_manual_stop(&instance.run_folder()?, previous.as_deref())).await
    }

    /// Read this instance's private service status, returning null when no record exists.
    /// Reject an unsafe run folder, an unreadable file or an invalid record.
    #[napi]
    pub async fn read_service_status(&self) -> napi::Result<Value> {
        let instance = self.instance.clone().map_err(napi::Error::from_reason)?;
        blocking(move || {
            let status = read_service_status(&instance.run_folder()?).map_err(io::Error::other)?;
            serde_json::to_value(status).map_err(io::Error::other)
        })
        .await
    }

    fn endpoint(
        instance: &Result<Instance, String>,
        presents_token: bool,
    ) -> Result<DaemonEndpoint, Value> {
        let instance = instance
            .as_ref()
            .map_err(|reason| wire_value(&JsonRpcError::internal(reason.clone())))?;
        DaemonEndpoint::for_instance(instance)
            .map(|endpoint| endpoint.presenting_token(presents_token))
            .map_err(|error| {
                wire_value(&JsonRpcError::internal(format!(
                    "This system has no run folder for the service: {error}"
                )))
            })
    }
}

/// Check the bundled service before the app opens its own feed. Return null when the app
/// owns updates. Reject a standalone path or a marker that cannot be read safely.
#[napi]
pub async fn read_installer_update(program: String) -> napi::Result<Option<InstallerUpdate>> {
    blocking(move || {
        let update =
            packaged_service_update(Path::new(&program))?.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(match update {
            PackagedUpdate::Desktop => None,
            PackagedUpdate::PackageManager(command) => Some(InstallerUpdate {
                command: Some(command.to_owned()),
            }),
            PackagedUpdate::Installer => Some(InstallerUpdate { command: None }),
        })
    })
    .await
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> napi::Result<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| napi::Error::from_reason(error.to_string()))?
        .map_err(|error| napi::Error::from_reason(error.to_string()))
}
