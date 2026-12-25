//! The WebSocket a Codex service is reached over, on the `AF_UNIX` socket the service listens on.
//! The platform waits for the advertised address of a newly started service. The process serving
//! it is held for the daemon's caller check while the socket lives.

use std::error::Error;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt as _, StreamExt as _};
use sidekicks_ipc::caller_process::provider_services::ProviderServiceHold;
use sidekicks_platforms::{PinnedUnixDomainStream, ProcessRecord, found_no_listener};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Bytes, Message};
use tokio_util::sync::CancellationToken;

use crate::service::process::LastingCodexService;
use crate::service::supervisor::CodexServiceDependencies;
use crate::session::errors::{CodexError, CodexUnansweredCause};

trait ServiceStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> ServiceStream for T {}

/// The largest frame and message the daemon reads from the Codex service, in bytes: Codex's own
/// client's figure, so nothing Codex's own tools read is refused here.
pub(crate) const CODEX_MAX_RECEIVED_MESSAGE_BYTES: usize = 128 * 1024 * 1024;

/// The largest message the daemon sends a service that names no limit of its own, in bytes: the
/// frame size a WebSocket server takes by default, which Codex names as its own limit.
const CODEX_DEFAULT_SENT_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// The address the service answers its app-server WebSocket at, over its socket.
const CODEX_SOCKET_ADDRESS: &str = "ws://localhost/";

/// The upgrade answer's header in which the service names the largest message it takes in one
/// frame; past it the service closes the socket.
const CODEX_MAX_UNFRAGMENTED_MESSAGE_BYTES_HEADER: &str =
    "x-codex-websocket-max-unfragmented-message-bytes";

/// Whether to wait for a listener or require a previously pinned process.
#[derive(Clone, Copy)]
pub(crate) enum CodexSocketWait<'a> {
    /// A service the daemon just started: the dial waits until it listens.
    UntilListening,
    /// The person's own service: the dial takes the socket as it is.
    Never,
    /// A retained service must still answer through its own listener.
    Rejoin(&'a LastingCodexService),
}

/// A connected listener that did not answer the WebSocket upgrade in time.
#[derive(Debug, thiserror::Error)]
#[error("the Codex service did not answer the WebSocket upgrade")]
pub(crate) struct UpgradeTimeout(#[source] tokio::time::error::Elapsed);

/// What one read of a service's socket gives.
#[derive(Debug)]
pub(crate) enum CodexSocketEvent {
    /// One message from the service, as its bytes; a binary message is handed on too, so it
    /// reaches the unparsable-message diagnostic.
    Message(Bytes),
    /// The socket closed, from either side; later reads give it again.
    Closed {
        /// How it closed, in words.
        reason: String,
    },
}

/// The sending half of one open WebSocket to a Codex service, which refuses a message past the
/// largest the service takes before it goes.
pub(crate) struct CodexServiceSocketSender {
    /// The socket's sending half.
    sink: SplitSink<WebSocketStream<Box<dyn ServiceStream>>, Message>,
    /// The largest message the service takes, in UTF-8 bytes.
    sent_message_byte_limit: usize,
    /// The serving process, held until both halves drop.
    hold: Option<Arc<ProviderServiceHold>>,
}

/// The receiving half of one open WebSocket to a Codex service.
pub(crate) struct CodexServiceSocketReceiver {
    /// The socket's receiving half.
    frames: SplitStream<WebSocketStream<Box<dyn ServiceStream>>>,
    /// The serving process, held until both halves drop.
    _hold: Option<Arc<ProviderServiceHold>>,
}

impl CodexServiceSocketSender {
    /// The largest message the service takes, in UTF-8 bytes, as it named it when the socket
    /// opened, or 16 MiB when it named none.
    pub(crate) fn sent_message_byte_limit(&self) -> usize {
        self.sent_message_byte_limit
    }

    /// The record of the process serving the socket, `None` where the system could not read it.
    pub(crate) fn serving_process(&self) -> Option<&ProcessRecord> {
        self.hold.as_ref()?.serving_process()
    }

    /// Sends `text`, the encoded message of `method`, as one text frame. Fails with
    /// `CodexError::RequestTooLarge`, nothing sent, past the service's limit, and with
    /// `CodexError::Transport` before it is queued. An interrupted flush may have
    /// reached the service. Keep `queued` set until delivery is confirmed.
    pub(crate) async fn send_text(
        &mut self,
        method: &str,
        text: String,
        queued: &AtomicBool,
    ) -> Result<(), CodexError> {
        send_within_limit(
            &mut self.sink,
            self.sent_message_byte_limit,
            method,
            text,
            queued,
        )
        .await
    }

    /// Sends a final close frame after the local reader stops. Fails
    /// with `CodexError::Transport` when the close could not be sent.
    pub(crate) async fn close(mut self) -> Result<(), CodexError> {
        self.sink.close().await.map_err(|error| {
            transport_failure("the Codex service's WebSocket could not be closed", error)
        })
    }
}

impl CodexServiceSocketReceiver {
    /// The next message from the service, or its close. Fails with `CodexError::Transport` when
    /// the socket could not be read, a message past the receive limit among them.
    pub(crate) async fn receive(&mut self) -> Result<CodexSocketEvent, CodexError> {
        receive_event(&mut self.frames).await
    }
}

/// Dials and upgrades within the startup bound, holding the serving process until both halves
/// drop. A guest holds its own listener process. Fails on cancellation, timeout or dial error.
pub(crate) async fn dial_service(
    socket: &Path,
    wait: CodexSocketWait<'_>,
    dependencies: &CodexServiceDependencies,
    cancel: &CancellationToken,
) -> Result<(CodexServiceSocketSender, CodexServiceSocketReceiver), CodexError> {
    let connect = async {
        let Some(guest) = &dependencies.guest else {
            let connection = match wait {
                CodexSocketWait::UntilListening => {
                    PinnedUnixDomainStream::connect_when_listening(socket).await
                }
                CodexSocketWait::Never | CodexSocketWait::Rejoin(_) => {
                    PinnedUnixDomainStream::connect(socket).await
                }
            }
            .map_err(|error| {
                let what = if found_no_listener(&error) {
                    "nothing listens on the Codex service's socket"
                } else {
                    "the Codex service's socket could not be reached"
                };
                transport_failure(what, error)
            })?;
            let (stream, hold) = dependencies
                .provider_services
                .hold_serving(crate::DESCRIPTOR.id, connection)
                .await
                .map_err(|error| {
                    transport_failure(
                        "the process serving the Codex service's socket could not be held",
                        error,
                    )
                })?;
            if let CodexSocketWait::Rejoin(service) = wait {
                let same = hold
                    .serving_process()
                    .is_some_and(|peer| service.record().same_process(peer));
                if !same
                    || service.has_ended().await.map_err(|error| {
                        transport_failure("the retained Codex service could not be checked", error)
                    })?
                {
                    return Err(CodexError::Transport {
                        detail: "The retained Codex service changed its listener.".to_owned(),
                        cause: None,
                    });
                }
            }
            return Ok((
                Box::new(stream) as Box<dyn ServiceStream>,
                Some(Arc::new(hold)),
            ));
        };
        if matches!(wait, CodexSocketWait::Rejoin(_)) {
            return Err(CodexError::Transport {
                detail: "A retained Codex service cannot move to a distribution.".to_owned(),
                cause: None,
            });
        }
        let stream = sidekicks_provider::wsl::connect(
            &dependencies.spawner,
            &guest.place,
            &crate::DESCRIPTOR,
            socket,
            matches!(wait, CodexSocketWait::UntilListening),
        )
        .await
        .map_err(|error| transport_failure("the Codex service could not be reached", error))?;
        Ok((Box::new(stream) as Box<dyn ServiceStream>, None))
    };
    let dial = async {
        let deadline = tokio::time::Instant::now() + dependencies.startup_timeout;
        let (stream, hold) =
            tokio::time::timeout_at(deadline, connect)
                .await
                .map_err(|error| {
                    transport_failure("the Codex service could not be reached", error)
                })??;
        tokio::time::timeout_at(deadline, upgrade(stream, hold))
            .await
            .map_err(|error| {
                transport_failure("the Codex service did not answer", UpgradeTimeout(error))
            })?
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(CodexError::Transport {
            detail: "the dial to the Codex service was canceled".to_owned(), cause: None,
        }),
        result = dial => result,
    }
}

async fn upgrade(
    stream: Box<dyn ServiceStream>,
    hold: Option<Arc<ProviderServiceHold>>,
) -> Result<(CodexServiceSocketSender, CodexServiceSocketReceiver), CodexError> {
    let (web_socket, sent_message_byte_limit) = open_codex_web_socket(stream).await?;
    let (sink, frames) = web_socket.split();
    Ok((
        CodexServiceSocketSender {
            sink,
            sent_message_byte_limit,
            hold: hold.clone(),
        },
        CodexServiceSocketReceiver {
            frames,
            _hold: hold,
        },
    ))
}

// Upgrades `stream` to the service's WebSocket: the receive caps at what Codex's own client takes,
// no compression offered (tungstenite offers none), and the service's own limit on sent messages
// read from its upgrade answer, a positive whole number, or 16 MiB where it names none.
async fn open_codex_web_socket<Stream>(
    stream: Stream,
) -> Result<(WebSocketStream<Stream>, usize), CodexError>
where
    Stream: AsyncRead + AsyncWrite + Unpin,
{
    let config = WebSocketConfig::default()
        .max_message_size(Some(CODEX_MAX_RECEIVED_MESSAGE_BYTES))
        .max_frame_size(Some(CODEX_MAX_RECEIVED_MESSAGE_BYTES));
    let (web_socket, response) =
        tokio_tungstenite::client_async_with_config(CODEX_SOCKET_ADDRESS, stream, Some(config))
            .await
            .map_err(|error| {
                transport_failure("the Codex service refused the WebSocket upgrade", error)
            })?;
    let sent_message_byte_limit = response
        .headers()
        .get(CODEX_MAX_UNFRAGMENTED_MESSAGE_BYTES_HEADER)
        .and_then(|named| named.to_str().ok())
        .and_then(|named| named.trim().parse::<usize>().ok())
        .filter(|&limit| limit > 0)
        .unwrap_or(CODEX_DEFAULT_SENT_MESSAGE_BYTES);
    Ok((web_socket, sent_message_byte_limit))
}

// Sends `text` as one text frame, refused before it goes past `limit`: the service closes the
// socket on a larger message, and a message is never split into frames.
async fn send_within_limit<Stream>(
    sink: &mut SplitSink<WebSocketStream<Stream>, Message>,
    limit: usize,
    method: &str,
    text: String,
    queued: &AtomicBool,
) -> Result<(), CodexError>
where
    Stream: AsyncRead + AsyncWrite + Unpin,
{
    if text.len() > limit {
        return Err(CodexError::RequestTooLarge {
            method: method.to_owned(),
            encoded_bytes: text.len(),
            limit,
        });
    }
    sink.feed(Message::Text(text.into()))
        .await
        .map_err(|error| {
            transport_failure(
                "the Codex service's WebSocket did not take a message",
                error,
            )
        })?;
    queued.store(true, Ordering::Relaxed);
    sink.flush().await.map_err(|error| CodexError::Unanswered {
        method: method.to_owned(),
        cause: CodexUnansweredCause::ConnectionClosed {
            reason: error.to_string(),
        },
    })?;
    queued.store(false, Ordering::Relaxed);
    Ok(())
}

// The next message or the close; a ping is answered by tungstenite itself, and a raw frame never
// arrives on a read.
async fn receive_event<Stream>(
    frames: &mut SplitStream<WebSocketStream<Stream>>,
) -> Result<CodexSocketEvent, CodexError>
where
    Stream: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let Some(frame) = frames.next().await else {
            return Ok(CodexSocketEvent::Closed {
                reason: "the WebSocket ended".to_owned(),
            });
        };
        let message = frame.map_err(|error| {
            transport_failure("the Codex service's WebSocket could not be read", error)
        })?;
        match message {
            Message::Text(text) => return Ok(CodexSocketEvent::Message(Bytes::from(text))),
            Message::Binary(bytes) => return Ok(CodexSocketEvent::Message(bytes)),
            Message::Close(close_frame) => {
                let reason = close_frame.map_or_else(
                    || "the WebSocket closed with no code".to_owned(),
                    // The reason can quote a challenge, browser URL or credential.
                    |frame| format!("the WebSocket closed with code {}", u16::from(frame.code)),
                );
                return Ok(CodexSocketEvent::Closed { reason });
            }
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
        }
    }
}

// A failure of the socket as the transport error the connection raises, keeping its cause.
fn transport_failure(what: &str, error: impl Into<Box<dyn Error + Send + Sync>>) -> CodexError {
    CodexError::Transport {
        detail: what.to_owned(),
        cause: Some(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    use tokio_tungstenite::tungstenite::http::HeaderValue;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    use super::{
        CODEX_MAX_UNFRAGMENTED_MESSAGE_BYTES_HEADER, CodexSocketEvent, open_codex_web_socket,
        receive_event, send_within_limit,
    };
    use crate::session::errors::CodexError;

    #[tokio::test]
    async fn a_message_past_the_named_limit_is_refused_unsent_and_the_close_reads() {
        let (client_side, server_side) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            #[expect(
                clippy::result_large_err,
                reason = "tungstenite's upgrade callback fixes its error type"
            )]
            let name_limit =
                |_request: &Request, mut response: Response| -> Result<Response, ErrorResponse> {
                    response.headers_mut().insert(
                        CODEX_MAX_UNFRAGMENTED_MESSAGE_BYTES_HEADER,
                        HeaderValue::from_static("8"),
                    );
                    Ok(response)
                };
            let mut server = tokio_tungstenite::accept_hdr_async(server_side, name_limit)
                .await
                .expect("the upgrade is answered");
            let first = server
                .next()
                .await
                .expect("a message arrives")
                .expect("the message reads");
            server
                .close(Some(CloseFrame {
                    code: CloseCode::Normal,
                    reason: "service stopping".into(),
                }))
                .await
                .expect("the close is sent");
            first
        });
        let (web_socket, limit) = open_codex_web_socket(client_side)
            .await
            .expect("the upgrade succeeds");
        assert_eq!(limit, 8);
        let (mut sink, mut frames) = web_socket.split();
        let queued = std::sync::atomic::AtomicBool::new(false);
        let refused = send_within_limit(
            &mut sink,
            limit,
            "turn/start",
            "123456789".to_owned(),
            &queued,
        )
        .await
        .expect_err("nine bytes are past the limit");
        assert!(matches!(
            refused,
            CodexError::RequestTooLarge {
                encoded_bytes: 9,
                limit: 8,
                ..
            }
        ));
        send_within_limit(&mut sink, limit, "turn/start", "abc".to_owned(), &queued)
            .await
            .expect("three bytes are within the limit");
        let CodexSocketEvent::Closed { reason } =
            receive_event(&mut frames).await.expect("the close reads")
        else {
            panic!("the service sends nothing but its close");
        };
        assert_eq!(reason, "the WebSocket closed with code 1000");
        let first = server.await.expect("the server task ends");
        assert_eq!(first, Message::Text("abc".into()));
    }
}
