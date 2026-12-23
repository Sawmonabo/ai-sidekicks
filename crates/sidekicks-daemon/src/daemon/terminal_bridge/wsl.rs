//! The host opens one waiting stream per running distribution. Only an accepted local client
//! counts as work. Each HTTP connection uses that stream alone, including the caller's identity.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use futures::FutureExt as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sidekicks_contracts::daemon::lifecycle::DaemonDistributionStart;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::place::WslPlace;
use sidekicks_ipc::caller_process::contract::CallerProcessReader;
use sidekicks_ipc::caller_process::descent::CallerCheck;
use sidekicks_ipc::caller_process::provider_services::guest_services;
use sidekicks_ipc::caller_process::system_reader::ProcessTableReader;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_platforms::wsl::{self, Operation, WslStream};
use sidekicks_platforms::{DaemonInstance, ProcessRecord, RUN_FOLDER_FILE_MODE, Spawner};
use sidekicks_provider::bearer_token::BearerToken;
use sidekicks_std::file::atomic_write::write_file_atomically;
use tokio::sync::OnceCell;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;

use super::socket::{Socket, accept_with_capacity};
use super::{Bridge, CONNECTION_DEADLINE, Caller};
use crate::daemon::run_folder::prepare_run_folder;

/// Requests on the private host-to-guest channel.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Request {
    /// Bind the endpoint on demand and confirm it is ready.
    Ensure,
    /// Check one local caller and relay its connection to the host.
    Accept,
}

impl Operation for Request {
    const SERVICE: &'static str = "terminal-bridge";
}

/// Each distribution owns its own endpoint, process reader and secret.
pub(crate) struct GuestBridge {
    instance: DaemonInstance,
    endpoint: OnceCell<Endpoint>,
}

struct Endpoint {
    socket: Socket,
    token: BearerToken,
}

impl GuestBridge {
    /// The listener binds on the first host request so a bind failure affects only the bridge.
    pub(crate) fn new(instance: DaemonInstance) -> Self {
        Self {
            instance,
            endpoint: OnceCell::new(),
        }
    }

    /// Checks the process locally before forwarding a single connection to the daemon.
    pub(crate) async fn serve(&self, arguments: Value, mut stream: WslStream) -> io::Result<()> {
        let request = serde_json::from_value(arguments)?;
        let endpoint = self.endpoint.get_or_try_init(|| self.bind()).await?;
        match request {
            Request::Ensure => stream.reply(&()).await,
            Request::Accept => {
                let (mut client, caller) = endpoint.socket.accept().await?;
                let _hold = wsl::hold_guest_request();
                stream
                    .reply(&(caller, endpoint.token.text().as_str()))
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

    async fn bind(&self) -> io::Result<Endpoint> {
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
        let token = BearerToken::mint().map_err(io::Error::other)?;
        let socket = Socket::bind(&folder, reader, &check).await?;
        write_file_atomically(
            &folder.token_path,
            token.text().to_string(),
            RUN_FOLDER_FILE_MODE,
        )
        .await
        .map_err(io::Error::other)?;
        Ok(Endpoint { socket, token })
    }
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
pub(super) async fn follow(bridge: Arc<Bridge>, spawner: Spawner) {
    let mut running = wsl::running_distributions(&spawner);
    let mut listeners = HashMap::new();
    loop {
        {
            let places = running.borrow_and_update();
            listeners.retain(|place, _| places.contains(place));
            for place in places.iter() {
                listeners.entry(place.clone()).or_insert_with(|| {
                    AbortOnDropHandle::new(tokio::spawn(listen(
                        Arc::clone(&bridge),
                        spawner.clone(),
                        place.clone(),
                    )))
                });
            }
        }
        if running.changed().await.is_err() {
            return;
        }
    }
}

async fn listen(bridge: Arc<Bridge>, spawner: Spawner, place: WslPlace) {
    let mut calls = JoinSet::new();
    loop {
        let accepted = accept_with_capacity(&mut calls, accept(&spawner, &place)).await;
        match accepted {
            Ok(Some((stream, process, token))) => {
                let caller = process.map(|process| Caller {
                    process,
                    place: Some(place.clone()),
                });
                calls.spawn(Arc::clone(&bridge).connection(stream, caller, token));
            }
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, "a distribution's terminal connection ended early");
                tokio::time::sleep(super::overview::HOLD).await;
            }
        }
    }
}

async fn accept(
    spawner: &Spawner,
    place: &WslPlace,
) -> io::Result<Option<(WslStream, Option<ProcessRecord>, Arc<BearerToken>)>> {
    let Some(mut stream) = wsl::observe(spawner, place, &Request::Accept).await? else {
        return Ok(None);
    };
    let (process, token): (Option<ProcessRecord>, String) = stream.read_reply().await?;
    let token = BearerToken::kept(&token).ok_or_else(|| io::Error::other("invalid guest token"))?;
    Ok(Some((stream, process, Arc::new(token))))
}
