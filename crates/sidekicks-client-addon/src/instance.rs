//! The service selected by the desktop helper. All lifecycle operations recheck the same
//! private folder identity before opening a file or connecting to a socket.

use std::convert::Infallible;
use std::future::pending;
use std::io;

use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi_derive::napi;
use serde_json::Value;
use sidekicks_client::daemon_connection::handshake_wait::{HandshakeWaitEnd, wait_for_handshake};
use sidekicks_client::daemon_connection::{DaemonConnection, DaemonEndpoint, HANDSHAKE_DEADLINE};
use sidekicks_client::daemon_ending::{self, DaemonEnd, DaemonEndingTerms, DaemonEndingVerb};
use sidekicks_client::service_status::read_service_status;
use sidekicks_contracts::daemon::recovery::DaemonRepairingDetails;
use sidekicks_contracts::jsonrpc::message::JsonRpcError;
use sidekicks_platforms::service::{
    SelectedService, scheduled_service, while_signed_out, withdraw_banner,
};
use sidekicks_platforms::{DaemonInstance as Instance, ServiceOwner};
use tokio::sync::Mutex;

use super::{
    ConnectOutcome, DaemonEnded, DaemonEndingOutcome, DaemonEndingRequest, child_ended,
    connect_failed, connect_refused, connected, ending_error, ending_outcome, wire_value,
};

/// One daemon selected for the lifetime of the helper, including status reads and restarts.
#[napi]
pub struct DaemonInstance {
    instance: Result<Instance, String>,
    scheduled_start: Mutex<Option<SelectedService>>,
}

#[napi]
impl DaemonInstance {
    /// Pins the identity of a supplied private home. A refusal stays with this helper so that
    /// every operation reports it and none can fall through to the account's daemon.
    #[napi(constructor, catch_unwind)]
    pub fn new(isolated_home: Option<String>) -> Self {
        let instance = match isolated_home.map(std::path::PathBuf::from) {
            Some(home) => Instance::isolated(&home).map_err(|error| error.to_string()),
            None => Ok(Instance::Account),
        };
        Self {
            instance,
            scheduled_start: Mutex::new(None),
        }
    }

    /// Connects to this instance, passing connection changes to `on_state`. An isolated
    /// instance always presents its token, even on systems that admit signed apps without one.
    #[napi]
    pub async fn connect(
        &self,
        presents_token: bool,
        on_state: ThreadsafeFunction<Value, (), Value, napi::Status, false>,
    ) -> ConnectOutcome {
        let endpoint = match self.endpoint(presents_token) {
            Ok(endpoint) => endpoint,
            Err(error) => return connect_refused(error),
        };
        match DaemonConnection::connect(endpoint).await {
            Ok(connection) => self.accept(connection, on_state).await,
            Err(error) => connect_failed(&error),
        }
    }

    /// Waits for a starting daemon's handshake, doubling pauses from 50 ms to 1 s while no
    /// socket answers or no token is written. Each repair answer sends `DaemonRepairingDetails`
    /// to `on_repairing` and extends the deadline. Both this wait and [`Self::connect`] verify
    /// the responder until a scheduled start succeeds.
    #[napi]
    pub async fn wait_for_daemon(
        &self,
        presents_token: bool,
        on_state: ThreadsafeFunction<Value, (), Value, napi::Status, false>,
        on_repairing: ThreadsafeFunction<Value, (), Value, napi::Status, false>,
    ) -> ConnectOutcome {
        let endpoint = match self.endpoint(presents_token) {
            Ok(endpoint) => endpoint,
            Err(error) => return connect_refused(error),
        };
        let repairing = move |details: DaemonRepairingDetails| {
            let details = serde_json::to_value(details).expect("a repair's count writes as JSON");
            // A count the helper no longer takes has no one left to tell; the wait goes on for the
            // connect's own answer.
            let _status = on_repairing.call(details, ThreadsafeFunctionCallMode::NonBlocking);
        };
        match wait_for_handshake(
            endpoint,
            HANDSHAKE_DEADLINE,
            repairing,
            pending::<Infallible>(),
        )
        .await
        {
            Ok(HandshakeWaitEnd::Connected(connection)) => self.accept(connection, on_state).await,
            Ok(HandshakeWaitEnd::Ended(never)) => match never {},
            Err(error) => connect_failed(&error),
        }
    }

    async fn accept(
        &self,
        connection: DaemonConnection,
        on_state: ThreadsafeFunction<Value, (), Value, napi::Status, false>,
    ) -> ConnectOutcome {
        // A later start cannot lose its verification to an earlier handshake.
        let mut pending_start = self.scheduled_start.lock().await;
        if let Some(selected) = pending_start.as_ref() {
            if let Err(error) =
                daemon_ending::verify_scheduled_service(connection.client(), selected.clone()).await
            {
                drop(pending_start);
                connection.close().await;
                return connect_refused(wire_value(&JsonRpcError::internal(error.to_string())));
            }
            *pending_start = None;
        }
        drop(pending_start);
        connected(connection, on_state)
    }

    /// Ends the daemon through the shared client. It flushes, sends `request`, waits for the
    /// drain bound, then sends the terminate signal and kills after the grace period. The
    /// handshake presents the token as `connect` does. Returns the outcome or a wire error.
    #[napi]
    pub async fn end_daemon(
        &self,
        request: DaemonEndingRequest,
        presents_token: bool,
    ) -> DaemonEndingOutcome {
        let verb = match request {
            DaemonEndingRequest::Stop => DaemonEndingVerb::Stop,
            DaemonEndingRequest::Restart => DaemonEndingVerb::Restart,
        };
        let ended = match self.endpoint(presents_token) {
            Ok(endpoint) => {
                daemon_ending::end_daemon(endpoint, verb, &DaemonEndingTerms::default())
                    .await
                    .map_err(|error| ending_error(&error))
            }
            Err(error) => Err(error),
        };
        if ended.is_ok()
            && verb == DaemonEndingVerb::Stop
            && matches!(self.instance, Ok(Instance::Account))
            && let Some(cancel) = scheduled_service().and_then(|schedule| schedule.cancel_restart)
            && let Err(error) = blocking(cancel).await
        {
            return ending_outcome(Err(wire_value(&JsonRpcError::internal(error.to_string()))));
        }
        ending_outcome(ended.map(|end| match end {
            DaemonEnd::NotRunning => DaemonEnded::NotRunning,
            DaemonEnd::StoppedWhileRepairing => DaemonEnded::StoppedWhileRepairing,
            DaemonEnd::Exited => DaemonEnded::Exited,
            DaemonEnd::Ended(end) => child_ended(end),
            DaemonEnd::ProcessNotFound => DaemonEnded::ProcessNotFound,
        }))
    }

    /// Starts the account daemon through the system's scheduler. Answers false where the
    /// desktop owns a detached launch, including every isolated instance.
    #[napi]
    pub async fn start_scheduled_service(&self, program: String) -> napi::Result<bool> {
        if !self.is_account()? {
            return Ok(false);
        }
        let Some(schedule) = scheduled_service() else {
            return Ok(false);
        };
        let mut pending_start = self.scheduled_start.lock().await;
        let started = blocking(move || {
            let current = schedule.service.read()?;
            schedule.start(&current, ServiceOwner::App, std::path::Path::new(&program))
        })
        .await?;
        *pending_start = started;
        Ok(pending_start.is_some())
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
    pub async fn withdraw_banner(&self, moment_id: String) -> napi::Result<()> {
        if self.is_account()? {
            blocking(move || withdraw_banner(&moment_id)).await?;
        }
        Ok(())
    }

    fn is_account(&self) -> napi::Result<bool> {
        self.instance
            .as_ref()
            .map(|instance| matches!(instance, Instance::Account))
            .map_err(|error| napi::Error::from_reason(error.clone()))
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

    fn endpoint(&self, presents_token: bool) -> Result<DaemonEndpoint, Value> {
        self.instance()
            .and_then(DaemonEndpoint::for_instance)
            .map(|endpoint| endpoint.presenting_token(presents_token))
            .map_err(|error| {
                wire_value(&JsonRpcError::internal(format!(
                    "This system has no run folder for the service: {error}"
                )))
            })
    }

    fn instance(&self) -> io::Result<&Instance> {
        self.instance
            .as_ref()
            .map_err(|reason| io::Error::other(reason.clone()))
    }
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> napi::Result<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| napi::Error::from_reason(error.to_string()))?
        .map_err(|error| napi::Error::from_reason(error.to_string()))
}
