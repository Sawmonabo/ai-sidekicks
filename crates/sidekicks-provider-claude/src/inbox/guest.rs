//! The distribution owns its socket files. A private stream holds each listener or process
//! address, and accepted connections travel on separate streams.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{
    LocalSocketListener, LocalSocketListenerExt as _, LocalSocketStream, Spawner, connect_socket,
    current_user_id,
};
use sidekicks_std::mutex_lock::lock;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, copy_bidirectional};
use uuid::Uuid;

use super::address::{fresh_process_socket, is_peer_socket, socket_folder, socket_name};
use super::listener::{bind_inbox, remove_if_socket, remove_left_sockets};

static LISTENERS: LazyLock<Mutex<HashMap<Uuid, Weak<LocalSocketListener>>>> =
    LazyLock::new(Mutex::default);

/// The guest creates the names of all sockets it binds or removes.
#[derive(Serialize, Deserialize)]
pub(super) enum Operation {
    Listen {
        place: WslPlace,
        session: Option<SessionId>,
    },
    Accept(Uuid),
    Process,
    Connect(PathBuf),
    WriteAnswer(PathBuf),
}

struct Registration(Uuid);

impl Drop for Registration {
    fn drop(&mut self) {
        lock(&LISTENERS).remove(&self.0);
    }
}

struct ProcessSocket(PathBuf);

impl Drop for ProcessSocket {
    fn drop(&mut self) {
        if let Err(error) = remove_if_socket(&self.0) {
            tracing::warn!(%error, "removing a distribution process's inbox failed");
        }
    }
}

/// Serves one private inbox operation. Losing its stream releases the listener or process name.
pub(crate) fn serve(spawner: &Spawner, mut stream: WslStream) -> BoxFuture<'_, io::Result<()>> {
    Box::pin(async move {
        let folder = || {
            let environment = wsl::guest_environment(spawner)?.snapshot();
            let user = current_user_id().ok_or(io::ErrorKind::Unsupported)?;
            Ok::<_, io::Error>(PathBuf::from(socket_folder(&environment, user)))
        };
        match stream.read_reply().await? {
            Operation::Listen { place, session } => {
                let folder = folder()?;
                if session.is_none() {
                    remove_left_sockets(&folder).await?;
                }
                let address = folder.join(socket_name(session.as_ref(), Some(&Place::Wsl(place))));
                let listener = Arc::new(bind_inbox(&address).await?);
                let key = mint_uuid_v7();
                lock(&LISTENERS).insert(key, Arc::downgrade(&listener));
                let _registered = Registration(key);
                stream.reply(&(key, address)).await?;
                wait_for_release(&mut stream).await
            }
            Operation::Process => {
                let socket = ProcessSocket(fresh_process_socket(&folder()?)?);
                stream.reply(&socket.0).await?;
                wait_for_release(&mut stream).await
            }
            Operation::Accept(key) => {
                let listener = lock(&LISTENERS)
                    .get(&key)
                    .and_then(Weak::upgrade)
                    .ok_or(io::ErrorKind::NotConnected)?;
                let connection = tokio::select! {
                    accepted = listener.accept() => accepted?,
                    closed = wait_for_release(&mut stream) => return closed,
                };
                drop(listener);
                forward(stream, connection).await
            }
            Operation::Connect(address) => forward(stream, peer(&address).await?).await,
            Operation::WriteAnswer(address) => {
                let _hold = wsl::hold_guest_request();
                let mut sender = peer(&address).await?;
                tokio::io::copy(&mut stream, &mut sender).await?;
                sender.shutdown().await?;
                stream.reply(&()).await
            }
        }
    })
}

async fn peer(address: &Path) -> io::Result<LocalSocketStream> {
    if !is_peer_socket(address) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    connect_socket(address).await
}

async fn forward(mut stream: WslStream, mut connection: LocalSocketStream) -> io::Result<()> {
    stream.reply(&()).await?;
    let _hold = wsl::hold_guest_request();
    copy_bidirectional(&mut stream, &mut connection).await?;
    Ok(())
}

async fn wait_for_release(stream: &mut WslStream) -> io::Result<()> {
    match stream.read(&mut [0]).await? {
        0 => Ok(()),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}
