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
    LocalSocketListener, LocalSocketListenerExt as _, LocalSocketStream, ProcessRecord, Spawner,
    connect_socket, current_user_id,
};
use sidekicks_provider::driver::import::terminal::{TerminalInvocation, TerminalRead};
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_provider::wsl::{GuestRoots, guest_child_process};
use sidekicks_std::mutex_lock::lock;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, copy_bidirectional};
use uuid::Uuid;

use super::address::{fresh_process_socket, is_peer_socket, socket_folder, socket_name};
use super::listener::{bind_inbox, remove_if_socket, remove_left_sockets};
use crate::live_sessions::{RegistryWatch, conversation_writer, terminal_session};
use crate::session::conversation_file::{
    find_claude_conversation_file, find_claude_taken_messages, peer_replies, send_history,
    terminal_input, terminal_page,
};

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
    Terminal {
        roots: Box<GuestRoots>,
        operation: TerminalOperation,
    },
}

/// Operations on a terminal in the selected login's process and file namespace.
#[derive(Serialize, Deserialize)]
pub(crate) enum TerminalOperation {
    /// Select the unique live registry owner of the scoped reference.
    Receiver {
        /// Configuration folder in Linux spelling.
        folder: PathBuf,
        /// Distribution included in the session reference.
        place: WslPlace,
        /// The daemon's scoped reference.
        reference: String,
    },
    /// Follow a single configuration home in the existing login.
    WatchWriters(PathBuf),
    /// Check a saved conversation against this login's own process registry.
    Writer {
        /// Configuration home on the distribution's disk.
        folder: PathBuf,
        /// The saved provider conversation.
        session: String,
        /// The daemon's live child on this conversation when present.
        child: Option<Uuid>,
        /// Follow an already admitted turn until the writer exits.
        read: WriterRead,
    },
    /// Write to the exact process selected before preparing the exchange.
    Write {
        /// The provider's own socket path.
        address: PathBuf,
        /// Process identity including start and boot.
        expected: ProcessRecord,
    },
    /// Look for the original message in this distribution's record.
    Receipt {
        /// The terminal's selected configuration home.
        folder: PathBuf,
        /// The provider's conversation id.
        session: String,
        /// The message id carried into the conversation.
        message: String,
    },
    /// Resolve the provider's read position on the original home.
    WaitTurn {
        /// Selected configuration home.
        folder: PathBuf,
        /// Native conversation id.
        session: String,
        /// Selected position in its active transcript.
        position: sidekicks_provider::driver::import::terminal::TurnPosition,
    },
    /// Read the specific turn requested, or the latest when not specified.
    Turn {
        /// The terminal's selected configuration home.
        folder: PathBuf,
        /// Provider's own conversation id.
        session: String,
        /// Turn from the delivery receipt, when known.
        turn: Option<String>,
    },
    /// Stream a stable original record to the desktop's import mapper on return.
    Return {
        /// Original verified configuration.
        folder: PathBuf,
        /// Native session handle.
        session: String,
    },
    /// Read one page without creating a hosted copy.
    History {
        /// The terminal's selected configuration home.
        folder: PathBuf,
        /// Provider's native conversation.
        session: String,
        /// The caller's read options.
        request: TerminalRead,
    },
    /// Read only the input of an already admitted terminal callback.
    Invocation {
        /// The terminal's verified configuration home.
        folder: PathBuf,
        /// Original conversation, registered tool and call id.
        request: TerminalInvocation,
    },
    /// Observe a reply where the transcript lives.
    Transcript(peer_replies::distribution::Request),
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
            Operation::Terminal { roots, operation } => {
                roots.checked(spawner).await?;
                match operation {
                    TerminalOperation::Receiver {
                        folder,
                        place,
                        reference,
                    } => {
                        let session = terminal_session(&folder, Some(&place), &reference).await?;
                        stream.reply(&session).await
                    }
                    TerminalOperation::WatchWriters(folder) => {
                        let mut watch = RegistryWatch::open(folder).await?;
                        loop {
                            let entries = tokio::select! {
                                changed = watch.next() => changed?,
                                closed = wait_for_release(&mut stream) => return closed,
                            };
                            stream.reply(&entries).await?;
                        }
                    }
                    TerminalOperation::Writer {
                        folder,
                        session,
                        child,
                        read,
                    } => {
                        let app = child.map(guest_child_process).transpose()?;
                        let answer = tokio::select! {
                            owner = conversation_writer(&folder, &session, app, read) => owner?,
                            closed = wait_for_release(&mut stream) => return closed,
                        };
                        stream.reply(&answer).await
                    }
                    TerminalOperation::Write { address, expected } => {
                        if !is_peer_socket(&address) {
                            return Err(io::ErrorKind::InvalidInput.into());
                        }
                        let _hold = wsl::hold_guest_request();
                        let mut connection =
                            super::deliver::connect_terminal(&address, expected).await?;
                        stream.reply(&()).await?;
                        let line = stream.read_bytes_reply().await?;
                        connection.write_all(&line).await?;
                        connection.shutdown().await?;
                        stream.reply(&()).await
                    }
                    TerminalOperation::Receipt {
                        folder,
                        session,
                        message,
                    } => {
                        let file = find_claude_conversation_file(&folder, &session)
                            .await?
                            .ok_or(io::ErrorKind::NotFound)?;
                        let receipt = find_claude_taken_messages(&file, &[message]).await?;
                        stream.reply(&receipt).await
                    }
                    TerminalOperation::WaitTurn {
                        folder,
                        session,
                        position,
                    } => {
                        let turn = crate::session::conversation_file::terminal_wait_turn(
                            &folder, &session, &position,
                        )
                        .await?;
                        stream.reply(&turn).await
                    }
                    TerminalOperation::Turn {
                        folder,
                        session,
                        turn,
                    } => {
                        let file = find_claude_conversation_file(&folder, &session)
                            .await?
                            .ok_or(io::ErrorKind::NotFound)?;
                        let end = peer_replies::read_terminal_turn(&file, turn.as_deref()).await?;
                        stream.reply(&end).await
                    }
                    TerminalOperation::History {
                        folder,
                        session,
                        request,
                    } => {
                        let page = terminal_page(&folder, &session, &request)
                            .await
                            .map_err(io::Error::other)?;
                        reply_history(stream, serde_json::to_vec(&page)?).await
                    }
                    TerminalOperation::Invocation { folder, request } => {
                        let input = terminal_input(&folder, &request)
                            .await
                            .map_err(io::Error::other)?;
                        reply_history(stream, serde_json::to_vec(&input)?).await
                    }
                    TerminalOperation::Return { folder, session } => {
                        send_history(&folder, &session, stream).await
                    }
                    TerminalOperation::Transcript(request) => request.serve(stream).await,
                }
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

async fn reply_history(mut stream: WslStream, bytes: Vec<u8>) -> io::Result<()> {
    stream.reply(&bytes.len()).await?;
    for part in bytes.chunks(wsl::MAX_FRAME_BYTES) {
        stream.reply_bytes(part).await?;
    }
    Ok(())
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
