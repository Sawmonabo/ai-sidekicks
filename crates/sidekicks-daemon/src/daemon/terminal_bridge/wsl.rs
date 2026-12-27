//! The host opens one waiting stream per running distribution. Only an accepted local client
//! counts as work. HTTP and RPC share the guest's caller check and private run folder.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::error::Error;
use std::io;
use std::sync::Arc;

use futures::FutureExt as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sidekicks_client::daemon_connection::HANDSHAKE_DEADLINE;
use sidekicks_contracts::daemon::lifecycle::DaemonDistributionStart;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::place::WslPlace;
use sidekicks_ipc::caller_process::contract::CallerProcessReader;
use sidekicks_ipc::caller_process::descent::CallerCheck;
use sidekicks_ipc::caller_process::provider_services::guest_services;
use sidekicks_ipc::caller_process::system_reader::ProcessTableReader;
use sidekicks_ipc::protocol_negotiation::{CallerAdmission, GuestAdmission};
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_platforms::wsl::{self, Operation, WslStream};
use sidekicks_platforms::{
    DaemonInstance, DaemonRunFolder, LocalSocketListener, LocalSocketListenerExt as _,
    LocalSocketStream, ProcessRecord, RunFile, Spawner,
};
use sidekicks_provider::bearer_token::BearerToken;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{Mutex, Notify, OnceCell};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::socket::{Callers, Socket, accept_with_capacity};
use super::{Bridge, CONNECTION_DEADLINE, Caller};
use crate::daemon::run_folder::{prepare_run_folder, write_run_file_blocking};
use crate::ipc::local_gateway::{CONNECTION_CLOSE_WAIT, GuestGateway};

/// Requests on the private host-to-guest channel.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Request {
    /// Bind the endpoint on demand and confirm it is ready.
    Ensure,
    /// Check one local caller and relay its connection to the host.
    Accept,
    /// Resolve a registered tool caller in this distribution's process namespace.
    TerminalProcess,
}

impl Operation for Request {
    const SERVICE: &'static str = "terminal-bridge";
}

/// Each distribution owns its own endpoint, process reader and secret.
#[derive(Clone)]
pub(crate) struct GuestBridge {
    instance: DaemonInstance,
    endpoint: Arc<OnceCell<Endpoint>>,
}

struct Endpoint {
    callers: Callers,
    socket: OnceCell<Socket>,
    listening: Notify,
    gateway: Mutex<LocalSocketListener>,
    token: BearerToken,
}

// The server writes this envelope before it starts copying the local client's bytes.
#[derive(Serialize, Deserialize)]
enum Accepted {
    Http(Option<ProcessRecord>, String),
    Rpc,
}

enum Client {
    Http(LocalSocketStream),
    Rpc(LocalSocketStream),
}

impl GuestBridge {
    /// The listener binds on the first host request so a bind failure affects only the bridge.
    pub(crate) fn new(instance: DaemonInstance) -> Self {
        Self {
            instance,
            endpoint: Arc::new(OnceCell::new()),
        }
    }

    /// Checks the process locally before forwarding a single connection to the daemon.
    pub(crate) async fn serve(&self, arguments: Value, mut stream: WslStream) -> io::Result<()> {
        let request = serde_json::from_value(arguments)?;
        if matches!(request, Request::TerminalProcess) && self.endpoint.get().is_none() {
            // A replacement bridge never authenticated the old socket caller.
            return Err(io::ErrorKind::NotConnected.into());
        }
        if self.endpoint.get().is_none_or(|endpoint| {
            matches!(request, Request::Ensure) && endpoint.socket.get().is_none()
        }) {
            // A reset cancels this request. Keep the once-cell initializer alive
            // through publication so a retry waits for the same listeners, even
            // when a short temporary address would let it bind a different socket.
            let owner = self.clone();
            tokio::spawn(async move { owner.initialize(request).await }).await??;
        }
        match request {
            Request::Ensure => stream.reply(&()).await,
            Request::TerminalProcess => {
                let (caller, pids) = stream.read_reply().await?;
                let process = super::tools::terminal_process(caller, pids).await?;
                stream.reply(&process).await
            }
            Request::Accept => {
                let endpoint = self.endpoint.get().expect("the endpoint has initialized");
                endpoint.relay(stream).await
            }
        }
    }

    async fn initialize(&self, request: Request) -> io::Result<()> {
        let endpoint = self.endpoint.get_or_try_init(|| self.bind(request)).await?;
        if matches!(request, Request::Ensure) {
            // A terminal start retries HTTP and wakes an accept waiting on RPC alone.
            endpoint
                .socket
                .get_or_try_init(|| async { Socket::bind(&self.instance.run_folder()?).await })
                .await?;
            endpoint.listening.notify_one();
        }
        Ok(())
    }

    async fn bind(&self, request: Request) -> io::Result<Endpoint> {
        let folder = self.instance.run_folder()?;
        prepare_run_folder(&folder)
            .await
            .map_err(io::Error::other)?;
        let reader: Arc<dyn CallerProcessReader> =
            Arc::new(ProcessTableReader::for_this_program().map_err(io::Error::other)?);
        let check = CallerCheck::new(
            Arc::clone(&reader),
            Arc::new(sidekicks_shell::wsl::terminal_process_ids),
            Arc::clone(guest_services()),
        );
        let run = folder.clone();
        let (gateway, token) = tokio::task::spawn_blocking(move || {
            let token = BearerToken::mint().map_err(io::Error::other)?;
            let gateway = DaemonRunFolder::bind_bridge(&run.socket_path)?;
            write_run_file_blocking(&run, RunFile::Token, token.text().as_bytes())
                .map(drop)
                .map_err(io::Error::other)?;
            Ok::<_, io::Error>((Mutex::new(gateway), token))
        })
        .await??;
        let socket = OnceCell::new();
        // Bind the optional HTTP socket once. A failure here leaves RPC available.
        if matches!(request, Request::Accept)
            && let Err(error) = socket.get_or_try_init(|| Socket::bind(&folder)).await
        {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the distribution's terminal bridge could not bind"
            );
        }
        Ok(Endpoint {
            callers: Callers::new(reader, &check),
            socket,
            listening: Notify::new(),
            gateway,
            token,
        })
    }
}

impl Endpoint {
    async fn accept_http(&self) -> io::Result<LocalSocketStream> {
        loop {
            if let Some(socket) = self.socket.get() {
                return socket.accept().await;
            }
            self.listening.notified().await;
        }
    }

    async fn relay(&self, mut stream: WslStream) -> io::Result<()> {
        let gateway = self.gateway.lock().await;
        let client = tokio::select! {
            connected = gateway.accept() => Client::Rpc(connected?),
            connected = self.accept_http() => Client::Http(connected?),
        };
        drop(gateway);
        let _hold = wsl::hold_guest_request();
        match client {
            Client::Rpc(client) => self.relay_rpc(client, stream).await,
            Client::Http(client) => {
                let (mut client, caller) =
                    timeout(HANDSHAKE_DEADLINE, self.callers.identify(client)).await??;
                stream
                    .reply(&Accepted::Http(caller, self.token.text().to_string()))
                    .await?;
                timeout(
                    CONNECTION_DEADLINE,
                    tokio::io::copy_bidirectional(&mut client, &mut stream),
                )
                .await??;
                Ok(())
            }
        }
    }

    async fn relay_rpc(&self, client: LocalSocketStream, mut stream: WslStream) -> io::Result<()> {
        // Release the host to accept another connection before waiting on this client's hello.
        stream.reply(&Accepted::Rpc).await?;
        let mut client = timeout(HANDSHAKE_DEADLINE, async {
            let (mut client, process) = self.callers.pin(client).await?;
            // Wait for the client to start its handshake before walking the pinned chain.
            // No bytes from the socket may enter the stream before our own admission frame.
            let first = client.read_u8().await?;
            let admission = match self.callers.admission(process.as_ref()).await {
                CallerAdmission::TokenRequired => {
                    GuestAdmission::Client(self.token.text().to_string())
                }
                CallerAdmission::ProviderHook(origin) => {
                    Arc::into_inner(origin).map_or(GuestAdmission::Refused, GuestAdmission::Hook)
                }
                CallerAdmission::Refused | CallerAdmission::Signature => GuestAdmission::Refused,
            };
            stream.reply(&admission).await?;
            stream.write_u8(first).await?;
            Ok::<_, io::Error>(client)
        })
        .await??;

        // A subscription or a held tool call can outlive the HTTP connection deadline.
        // EOF from the host ends the relay even if the local writer stays open.
        let (mut requests, mut replies) = tokio::io::split(&mut client);
        let (mut input, mut output) = stream.split();
        let returning = tokio::io::copy(&mut input, &mut replies);
        tokio::pin!(returning);
        tokio::select! {
            sent = &mut returning => { sent?; }
            received = tokio::io::copy(&mut requests, &mut output) => {
                received?;
                output.shutdown().await?;
                timeout(CONNECTION_CLOSE_WAIT, returning).await??;
            }
        }
        Ok(())
    }
}

/// Verify the socket caller against this running distribution's own provider list.
pub(super) async fn terminal_process(
    spawner: &Spawner,
    place: &WslPlace,
    caller: &ProcessRecord,
    pids: &[u32],
) -> io::Result<Option<u32>> {
    let Some(mut stream) = wsl::observe(spawner, place, &Request::TerminalProcess).await? else {
        return Ok(None);
    };
    stream.reply(&(caller, pids)).await?;
    stream.read_reply().await
}

/// Only a locally authenticated CLI can ask to start the distribution on demand.
pub(super) fn register_start(
    registry: &mut MethodRegistryBuilder,
    spawner: &Spawner,
) -> Result<(), RegistrationError> {
    let spawner = spawner.clone();
    registry.register::<DaemonDistributionStart, _>(move |place: WslPlace, _: HandlerContext| {
        let spawner = spawner.clone();
        async move {
            wsl::request::<()>(&spawner, &place, &Request::Ensure)
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?;
            Ok(EmptyPayload {})
        }
        .boxed()
    })
}

/// Opening a pane should never start other distributions or keep an idle one running.
pub(super) async fn follow(bridge: Arc<Bridge>, gateway: GuestGateway) {
    let mut running = wsl::running_distributions(&bridge.spawner);
    let mut listeners: HashMap<WslPlace, (CancellationToken, AbortOnDropHandle<()>)> =
        HashMap::new();
    loop {
        {
            let places = running.borrow_and_update();
            listeners.retain(|place, (ended, _)| places.contains(place) && !ended.is_cancelled());
            for place in places.iter() {
                if let Entry::Vacant(entry) = listeners.entry(place.clone())
                    && let Some(ended) = wsl::server_disconnect(&bridge.spawner, place)
                {
                    let listener = listen(Arc::clone(&bridge), gateway.clone(), place.clone());
                    entry.insert((ended, AbortOnDropHandle::new(tokio::spawn(listener))));
                }
            }
        }
        if running.changed().await.is_err() {
            return;
        }
    }
}

async fn listen(bridge: Arc<Bridge>, gateway: GuestGateway, place: WslPlace) {
    let mut calls = JoinSet::new();
    loop {
        let accepted = accept_with_capacity(&mut calls, accept(&bridge.spawner, &place)).await;
        match accepted {
            Ok(Some((stream, Accepted::Http(process, token)))) => {
                if let Some(token) = BearerToken::kept(&token) {
                    let caller = process.map(|process| Caller {
                        process,
                        place: Some(place.clone()),
                    });
                    calls.spawn(Arc::clone(&bridge).connection(stream, caller, Arc::new(token)));
                } else {
                    tracing::warn!("invalid guest token");
                }
            }
            Ok(Some((stream, Accepted::Rpc))) => {
                let gateway = gateway.clone();
                let place = place.clone();
                calls.spawn(async move {
                    if let Err(error) = gateway.serve(stream, place).await {
                        tracing::debug!(
                            error = &error as &(dyn Error + 'static),
                            "a distribution's local connection closed"
                        );
                    }
                });
            }
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a distribution's terminal connection ended early"
                );
                tokio::time::sleep(super::overview::HOLD).await;
            }
        }
    }
}

async fn accept(spawner: &Spawner, place: &WslPlace) -> io::Result<Option<(WslStream, Accepted)>> {
    let Some(mut stream) = wsl::observe(spawner, place, &Request::Accept).await? else {
        return Ok(None);
    };
    let accepted = stream.read_reply().await?;
    Ok(Some((stream, accepted)))
}
