//! One JSON-RPC connection to a Codex service over its WebSocket: requests matched to their answers
//! under a deadline, the requests the service sends answered or held for the person, notifications
//! handed up, and a close that leaves no request waiting.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use sidekicks_contracts::app_identity::APP_DISPLAY_NAME;
use sidekicks_contracts::jsonrpc::message::JsonRpcId;
use sidekicks_provider::driver::contract::params_and_results::DriverCliVersionReport;
use sidekicks_provider::driver::error_causes::incompatible_handshake;
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::port::raw_provider_messages::{
    RawProviderMessages, record_raw_provider_message,
};
use sidekicks_std::error_description::describe_error;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::stored_column::StoredJsonFault;
use tokio::sync::{Mutex as AsyncMutex, Notify, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use self::asks::{HeldServerRequest, read_dropped_request};
pub(crate) use self::asks::{RequestCapacity, Reservation as FrameReservation};
use crate::DESCRIPTOR;
use crate::account::login::CodexLoginAccountParams;
use crate::app_server_protocol::{
    ACCOUNT_LOGIN_START_METHOD, ACCOUNT_LOGOUT_METHOD, ACCOUNT_RATE_LIMITS_READ_METHOD,
    ACCOUNT_READ_METHOD, CONFIG_READ_METHOD, CONFIG_REQUIREMENTS_READ_METHOD, INITIALIZE_METHOD,
    INITIALIZED_METHOD, MCP_SERVER_OAUTH_LOGIN_COMPLETED_METHOD, MCP_SERVER_OAUTH_LOGIN_METHOD,
    THREAD_FORK_METHOD, THREAD_RESUME_METHOD, THREAD_START_METHOD, THREAD_TIMELINE_LIST_METHOD,
};
use crate::event_normalizer::CODEX_OPT_OUT_NOTIFICATION_METHODS;
use crate::plugins::accounts::files::generation::{FileGeneration, ThreadInputs};
use crate::server_requests::{CodexAskKind, CodexServerRequestResponder, CodexTokenRefresher};
use crate::service::process::LaunchFolders;
use crate::service::registry::account_home_read::HeldServiceOnHome;
use crate::session::errors::{CodexError, CodexUnansweredCause};
use crate::transport::connection::write::{Dispatch, Outgoing, Selection};
use crate::transport::socket::{
    CodexDial, CodexServiceSocketReceiver, CodexServiceSocketSender, CodexSocketEvent,
};

mod asks;
mod origin;
mod pending;
mod receive;
#[cfg(test)]
pub(crate) mod scripted_service;
mod turns;
pub(crate) use turns::TurnChecks;
mod write;
pub(crate) use write::CodexRequests;

/// How long a request waits for its answer before it fails with `CodexError::Unanswered`.
pub(crate) const CODEX_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

// A nonresponsive peer must not hold up stopping its service.
const CLOSE_BOUND: Duration = Duration::from_secs(2);

/// The JSON-RPC version every message names.
const JSON_RPC_VERSION: &str = "2.0";

/// What runs on the connection's reader as a request's answer arrives, before any frame after it is
/// handed on, handed the answer's `result` where the service answered with one, `None` where it
/// answered with an error. It never runs for a request that went unanswered.
pub(crate) type CodexAnswerHook = Box<dyn FnOnce(Option<&RawValue>) + Send>;

// The logout receipt is an empty object, never null or a login receipt.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogoutReceipt {}

/// A held ask the connection let go of, so its card is withdrawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexForgottenRequest {
    /// The private key for this delivery on this connection.
    pub(crate) request_id: String,
    /// Who the ask was for.
    pub(crate) ask_kind: CodexAskKind,
    /// The conversation the ask names, or `None` when it names none.
    pub(crate) thread_id: Option<String>,
}

/// What one connection hands up: notifications and its close to `events`, routed asks to
/// `responder`, token refreshes to `token_refresher`, and public frames to `raw_messages`.
/// With no responder, every routed ask answers its own refusal;
/// with no refresher, a token refresh answers `-32601`. Both are in place from the connection's
/// start, before its `initialize`, so no request finds them missing.
pub(crate) struct CodexConnectionHandlers {
    /// Notifications, the drop and the held asks let go of.
    pub(crate) events: Arc<dyn CodexConnectionEvents>,
    /// Answers or holds each routed ask.
    pub(crate) responder: Option<Arc<dyn CodexServerRequestResponder>>,
    /// Answers refreshes for a service running on a handed login.
    pub(crate) token_refresher: Option<Arc<dyn CodexTokenRefresher>>,
    /// Where ordinary service frames are recorded while recording is on.
    pub(crate) raw_messages: Arc<PortRegistration<Arc<dyn RawProviderMessages>>>,
}

/// One WebSocket connection to a Codex service. The pending requests and held asks sit behind a
/// lock never held across an await; the socket's sending half, whose send awaits, sits behind an
/// async lock, so writers queue on the socket itself with no unbounded queue or extra task. One
/// reader task owns the receiving half and ends when the socket closes; letting go of the
/// connection closes it and ends that task.
pub(crate) struct CodexAppServerConnection {
    /// Managed files used by native thread loading on this socket.
    pub(crate) files: Option<Weak<FileGeneration>>,
    /// How an additional socket can prove it belongs to the same service.
    peer: CodexDial,
    /// What the connection and its reader share.
    shared: Arc<ConnectionShared>,
    /// The reader task, ended when the connection is let go of.
    reader: JoinHandle<()>,
}

/// What a connection, its reader and its answer tasks share.
struct ConnectionShared {
    /// Stops writes and privileged calls immediately while the halves still restrict descendants.
    retired: CancellationToken,
    /// Pending server requests and the tasks that answer them share one bound.
    requests: RequestCapacity,
    /// Sign-in connections have no raw recorder, even for malformed or delayed frames.
    raw_messages: Option<Arc<PortRegistration<Arc<dyn RawProviderMessages>>>>,
    /// The pending requests, the held asks and whether the connection closed.
    state: Mutex<ConnectionState>,
    /// Reconsider the first abandoned thread load's absolute deadline.
    abandoned_load: Notify,
    /// The socket's sending half; `None` once closed.
    writer: AsyncMutex<Option<Box<dyn ServiceMessageWriter>>>,
    /// The largest message the service takes, in UTF-8 bytes.
    sent_message_byte_limit: usize,
    /// Where notifications, the drop and the held asks let go of go.
    events: Arc<dyn CodexConnectionEvents>,
    /// Answers or holds each routed ask.
    responder: Option<Arc<dyn CodexServerRequestResponder>>,
    /// Answers each token refresh.
    token_refresher: Option<Arc<dyn CodexTokenRefresher>>,
}

/// The connection's bookkeeping, changed only under its lock.
struct ConnectionState {
    /// The id the next request takes.
    next_request_id: u64,
    /// Last request taken by the writer, in actual send order.
    written: u64,
    /// Each request waiting for its answer, by its id.
    pending: HashMap<u64, PendingRequest>,
    /// Every routed ask, reserved before intake under an opaque per-delivery key.
    held: HashMap<String, HeldServerRequest>,
    /// Refreshes and unsupported requests share the same wire ids as routed asks.
    automatic: HashSet<JsonRpcId>,
    /// Held asks whose answer is being sent, so a second answer cannot send another.
    answering: HashSet<String>,
    /// How the connection closed; `None` while it is open.
    close_reason: Option<String>,
    /// Whether a request went unanswered past its deadline with nothing from the service since.
    is_awaiting_answer: bool,
    /// When the service last sent a frame, which clears the silence a timeout counts.
    last_frame_at: Option<Instant>,
}

/// A request waiting for its answer: where the answer goes, and when the request was sent, `None`
/// until the socket has queued the request.
struct PendingRequest {
    is_private: bool,
    loads_thread: bool,
    inputs: Option<ThreadInputs>,
    answer_sender: oneshot::Sender<RequestAnswer>,
    sent_at: Option<(u64, Instant)>,
    on_answered: Option<CodexAnswerHook>,
}

/// What the service answered one request: its `result`, or the code and message of its error,
/// which the request names its method beside.
type RequestAnswer = Result<Box<RawValue>, ErrorAnswer>;

/// An error answer and the reason its data names, if present.
struct ErrorAnswer {
    code: i64,
    message: String,
    reason: Option<String>,
    data: Option<Box<Value>>,
}

#[derive(Serialize)]
struct OutboundRequest<'message, Params> {
    jsonrpc: &'static str,
    id: u64,
    method: &'message str,
    params: &'message Params,
}

/// A request's place among the pending ones, given up when the request ends however it ends.
struct PendingRequestSlot<'connection> {
    shared: &'connection ConnectionShared,
    request_id: u64,
}

/// The connection reports typed request withdrawals itself and forwards other notifications
/// to the service for conversation routing.
pub(crate) trait CodexConnectionEvents: Send + Sync {
    /// Whether the socket is dedicated to a private exchange such as a sign-in.
    fn is_private(&self) -> bool {
        false
    }

    /// A notification, with its params as sent (`null` when it sent none). Called on the
    /// connection's reader, in arrival order.
    fn notification(&self, method: &str, params: Box<RawValue>);

    /// The effective settings returned with a started, resumed or forked thread, in wire order.
    fn thread_loaded(&self, _reply: &RawValue) {}

    /// The socket closed without the daemon closing it: the connection dropped or the service
    /// ended. `reason` says how, in words.
    fn dropped(&self, reason: &str);

    /// Retire the exact deliveries lost on close, resolved by Codex, replaced under the same
    /// wire id or answered with a refusal because the intended answer exceeded the limit.
    fn held_requests_dropped(&self, dropped: Vec<CodexForgottenRequest>);

    /// The service answered a request that it drains toward its exit, in `message`, its own words:
    /// it takes no new work, while its running turns, reads and interrupts go on until it closes
    /// the connection. Called once per such answer, off the reader.
    fn service_draining(&self, message: &str);

    /// A request on the still open connection went unanswered past its deadline, `silent_for`
    /// after the send of the oldest request still unanswered or the service's last frame,
    /// whichever came later. Called once until the service next sends anything, which
    /// [`Self::answered_after_timeout`] reports.
    fn request_timed_out(&self, silent_for: Duration);

    /// The service sent something after a request went unanswered. Called on the reader.
    fn answered_after_timeout(&self);
}

/// The sending half of the socket a connection writes to.
trait ServiceMessageWriter: Send {
    /// The largest message the service takes, in UTF-8 bytes.
    fn sent_message_byte_limit(&self) -> usize;

    /// Sends `text`, the encoded message of `method`; refused unsent past the limit.
    fn send_text<'call>(
        &'call mut self,
        method: &'call str,
        text: String,
        queued: &'call AtomicBool,
    ) -> BoxFuture<'call, Result<(), CodexError>>;

    /// Closes the socket with the closing handshake.
    fn close(self: Box<Self>) -> BoxFuture<'static, Result<(), CodexError>>;
}

/// The receiving half of the socket a connection reads from.
trait ServiceMessageReader: Send {
    /// The next message or the close.
    fn receive(&mut self) -> BoxFuture<'_, Result<CodexSocketEvent, CodexError>>;
}

/// Opens the connection and reads its own version. A failed or timed-out
/// handshake drops the connection and closes its socket.
pub(crate) async fn open_codex_connection(
    sender: CodexServiceSocketSender,
    receiver: CodexServiceSocketReceiver,
    handlers: CodexConnectionHandlers,
    client_name: &str,
    handshake_timeout: Duration,
) -> Result<(CodexAppServerConnection, DriverCliVersionReport), CodexError> {
    let connection = CodexAppServerConnection::start(
        CodexDial::Additional(sender.id),
        Box::new(sender),
        Box::new(receiver),
        handlers,
    );
    // On because `thread/settings/update`, `thread/backgroundTerminals/*`, the thread's
    // `permissions` member and `thread/turns/list` answer only then. One service has one opt-out
    // list, so it is every notification no conversation on it reads.
    let initialize = json!({
        "clientInfo": { "name": client_name, "title": APP_DISPLAY_NAME, "version": "1" },
        "capabilities": {
            "experimentalApi": true,
            "requestAttestation": false,
            "optOutNotificationMethods": CODEX_OPT_OUT_NOTIFICATION_METHODS.as_slice(),
        },
    });
    let deadline = Instant::now() + handshake_timeout;
    let reply = connection
        .request_within(INITIALIZE_METHOD, &initialize, handshake_timeout)
        .await
        .map_err(|error| {
            if error.unsupported_method() == Some(INITIALIZE_METHOD) {
                CodexError::Driver(incompatible_handshake(&DESCRIPTOR, error))
            } else {
                error
            }
        })?;
    let report = crate::version::read_reported_version(&reply, client_name)?;
    let text = json!({
        "jsonrpc": JSON_RPC_VERSION,
        "method": INITIALIZED_METHOD,
        "params": {},
    });
    connection
        .shared
        .send_text(
            INITIALIZED_METHOD,
            text.to_string(),
            Outgoing::Notification,
            deadline,
            handshake_timeout,
        )
        .await?;
    Ok((connection, report))
}

impl CodexAppServerConnection {
    // Starts the reader on `reader` and answers the connection that writes to `writer`.
    fn start(
        peer: CodexDial,
        writer: Box<dyn ServiceMessageWriter>,
        mut reader: Box<dyn ServiceMessageReader>,
        handlers: CodexConnectionHandlers,
    ) -> Self {
        let shared = Arc::new(ConnectionShared {
            retired: CancellationToken::new(),
            requests: RequestCapacity::new(),
            abandoned_load: Notify::new(),
            state: Mutex::new(ConnectionState {
                next_request_id: 1,
                written: 0,
                pending: HashMap::new(),
                held: HashMap::new(),
                automatic: HashSet::new(),
                answering: HashSet::new(),
                close_reason: None,
                is_awaiting_answer: false,
                last_frame_at: None,
            }),
            sent_message_byte_limit: writer.sent_message_byte_limit(),
            writer: AsyncMutex::new(Some(writer)),
            raw_messages: (!handlers.events.is_private()).then_some(handlers.raw_messages),
            events: handlers.events,
            responder: handlers.responder,
            token_refresher: handlers.token_refresher,
        });
        let reader_shared = Arc::clone(&shared);
        let reader = tokio::spawn(async move {
            let receive = async {
                loop {
                    let received = tokio::select! {
                        biased;
                        () = reader_shared.retired.cancelled() => return,
                        result = reader.receive() => result,
                    };
                    match received {
                        Ok(CodexSocketEvent::Message(bytes)) => {
                            let written = reader_shared.lock_state().written;
                            reader_shared.receive(&bytes, written).await;
                        }
                        Ok(CodexSocketEvent::Closed { reason }) => {
                            reader_shared.handle_socket_closed(&reason);
                            return;
                        }
                        Err(error) => {
                            if reader_shared.events.is_private() {
                                reader_shared
                                    .handle_socket_closed("The Codex sign-in connection failed.");
                            } else {
                                reader_shared.handle_socket_closed(&describe_error(&error));
                            }
                            return;
                        }
                    }
                }
            };
            tokio::select! {
                biased;
                () = reader_shared.close_on_lost_load() => {}
                () = receive => {}
            }
        });
        Self {
            files: None,
            peer,
            shared,
            reader,
        }
    }

    /// Sends a request and answers its `result`, waiting at most [`CODEX_REQUEST_TIMEOUT`]. Fails
    /// as [`Self::request_within`] does.
    pub(crate) async fn request<Params: Serialize + Sync>(
        &self,
        method: &str,
        params: &Params,
    ) -> Result<Box<RawValue>, CodexError> {
        self.request_within(method, params, CODEX_REQUEST_TIMEOUT)
            .await
    }

    /// Sends a request and answers its explicit `result`, its write
    /// and its answer together waiting at most `timeout`. Fails with `CodexError::ProviderRequest`
    /// when the service answered with an error, `CodexError::RequestTooLarge`, nothing sent, past
    /// the largest message the service takes, `CodexError::Transport` when the connection was
    /// closed or the write failed, so nothing reached the service, and `CodexError::Unanswered`
    /// once the request may have reached the service and no answer came in time, a write that
    /// outlived it among them, or the connection closed first.
    pub(crate) async fn request_within<Params: Serialize + Sync>(
        &self,
        method: &str,
        params: &Params,
        timeout: Duration,
    ) -> Result<Box<RawValue>, CodexError> {
        self.request_hooked(method, params, timeout, None, None)
            .await
    }

    /// Send only while every guard still authorizes the start. After queueing,
    /// a stop needs the reply to interrupt the actual turn or call.
    pub(crate) async fn request_guarded_start<Params: Serialize + Sync>(
        &self,
        method: &str,
        params: &Params,
        guards: &[&CancellationToken],
    ) -> Result<Box<RawValue>, CodexError> {
        self.request_guarded_start_within(method, params, CODEX_REQUEST_TIMEOUT, guards, None)
            .await
    }

    /// Check withdrawal and any held account home before queueing. The deadline covers
    /// verification, delivery and the reply, with failures as in [`Self::request_within`].
    pub(crate) async fn request_guarded_start_within<Params: Serialize + Sync>(
        &self,
        method: &str,
        params: &Params,
        timeout: Duration,
        guards: &[&CancellationToken],
        home: Option<&HeldServiceOnHome>,
    ) -> Result<Box<RawValue>, CodexError> {
        let dispatch = Dispatch::Guarded {
            guards,
            selection: home.map(Selection::Home),
            on_queued: None,
        };
        self.request_hooked(method, params, timeout, None, Some(dispatch))
            .await
    }

    /// Account logout checks the held home and records dispatch before the flush.
    /// Both logout and in-memory switching leave the login unknown on an invalid receipt.
    pub(crate) async fn log_out(
        &self,
        withdrawn: &CancellationToken,
        account_logout: Option<(&HeldServiceOnHome, &(dyn Fn() + Sync))>,
    ) -> Result<(), CodexError> {
        let (home, on_queued) = account_logout.unzip();
        let guarded = Dispatch::Guarded {
            guards: &[withdrawn],
            selection: home.map(Selection::Home),
            on_queued,
        };
        let reply = self
            .request_hooked(
                ACCOUNT_LOGOUT_METHOD,
                &(),
                CODEX_REQUEST_TIMEOUT,
                None,
                Some(guarded),
            )
            .await?;
        read_codex_object::<LogoutReceipt>(reply.get())
            .map(|_| ())
            .ok_or_else(|| CodexError::Unanswered {
                method: ACCOUNT_LOGOUT_METHOD.to_owned(),
                cause: CodexUnansweredCause::InvalidReply,
            })
    }

    /// Sends a request as [`Self::request`] does, `on_answered` run on the reader at its answer's
    /// place among the service's frames. Fails as [`Self::request_within`] does.
    pub(crate) async fn request_ordered<Params: Serialize + Sync>(
        &self,
        method: &str,
        params: &Params,
        on_answered: CodexAnswerHook,
    ) -> Result<Box<RawValue>, CodexError> {
        self.request_hooked(
            method,
            params,
            CODEX_REQUEST_TIMEOUT,
            Some(on_answered),
            None,
        )
        .await
    }

    /// Refuse changed folders before sending a credential. Commit on the ordered receipt.
    pub(crate) async fn request_login(
        &self,
        params: &CodexLoginAccountParams,
        folders: &LaunchFolders,
        on_answered: CodexAnswerHook,
    ) -> Result<(), CodexError> {
        self.request_hooked(
            ACCOUNT_LOGIN_START_METHOD,
            params,
            CODEX_REQUEST_TIMEOUT,
            Some(on_answered),
            Some(Dispatch::guard_folders(&[], folders)),
        )
        .await
        .map(drop)
    }

    /// Whether the connection has closed, by either end.
    pub(crate) fn is_closed(&self) -> bool {
        self.shared.retired.is_cancelled() || self.shared.lock_state().close_reason.is_some()
    }

    /// Retirement invalidates work authorized by this specific connection.
    pub(crate) fn disconnected(&self) -> CancellationToken {
        self.shared.retired.child_token()
    }

    /// Closes the socket, failing every request in flight and letting go of every held ask;
    /// closing again does nothing. Fails with `CodexError::Transport` when the closing handshake
    /// could not be sent; the connection is closed either way.
    pub(crate) async fn close(&self) -> Result<(), CodexError> {
        self.shared.mark_closed("the daemon closed the connection");
        self.reader.abort();
        let close = async {
            match self.shared.writer.lock().await.take() {
                Some(writer) => writer.close().await,
                None => Ok(()),
            }
        };
        tokio::time::timeout(CLOSE_BOUND, close)
            .await
            .map_err(|error| CodexError::Transport {
                detail: "The Codex service connection did not close in time.".to_owned(),
                cause: Some(Box::new(error)),
            })?
    }

    /// Remaining bytes in the negotiated frame for optional context. Count the actual envelope
    /// with the widest possible request id, since the writer has yet to reserve it.
    pub(crate) fn request_room(&self, method: &str, params: &impl Serialize) -> usize {
        let request = OutboundRequest {
            jsonrpc: JSON_RPC_VERSION,
            id: u64::MAX,
            method,
            params,
        };
        serde_json::to_vec(&request).map_or(0, |bytes| {
            self.shared
                .sent_message_byte_limit
                .saturating_sub(bytes.len())
        })
    }

    async fn request_hooked<Params: Serialize + Sync>(
        &self,
        method: &str,
        params: &Params,
        timeout: Duration,
        on_answered: Option<CodexAnswerHook>,
        dispatch: Option<Dispatch<'_>>,
    ) -> Result<Box<RawValue>, CodexError> {
        let deadline = Instant::now() + timeout;
        let (answer_sender, mut answer) = oneshot::channel();
        let loads_thread = matches!(
            method,
            THREAD_START_METHOD | THREAD_RESUME_METHOD | THREAD_FORK_METHOD
        );
        let inputs = match &self.files {
            Some(files) if loads_thread => Some(FileGeneration::read(files, deadline).await?),
            _ => None,
        };
        let slot = self.shared.reserve_request(
            method,
            answer_sender,
            on_answered,
            loads_thread,
            inputs,
        )?;
        let text = serde_json::to_string(&OutboundRequest {
            jsonrpc: JSON_RPC_VERSION,
            id: slot.request_id,
            method,
            params,
        })
        .map_err(|error| CodexError::Transport {
            detail: format!("The \"{method}\" request could not be encoded."),
            cause: Some(Box::new(error)),
        })?;
        let request = Outgoing::Request {
            id: slot.request_id,
            dispatch,
        };
        let sent = self
            .shared
            .send_text(method, text, request, deadline, timeout)
            .await;
        // The reader takes the slot only after decoding the answer, before applying its
        // ordered effects. A deadline or interrupted flush must not overtake that commit.
        let reply = match sent {
            Err(error) if !matches!(error, CodexError::Unanswered { .. }) || slot.withdraw() => {
                return Err(error);
            }
            Err(error) => match answer.await {
                Ok(reply) => Ok(reply),
                Err(_) => return Err(error),
            },
            Ok(()) => match tokio::time::timeout_at(deadline, &mut answer).await {
                Ok(reply) => reply,
                Err(_) if self.shared.withdraw_timed_out(slot.request_id) => {
                    return Err(CodexError::Unanswered {
                        method: method.to_owned(),
                        cause: CodexUnansweredCause::Deadline { timeout },
                    });
                }
                Err(_) => answer.await,
            },
        };
        match reply {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(ErrorAnswer {
                code,
                message,
                reason,
                data,
            })) => {
                let mut refusal = CodexError::ProviderRequest {
                    method: method.to_owned(),
                    code,
                    message,
                    reason,
                    data,
                };
                if method == ACCOUNT_RATE_LIMITS_READ_METHOD && !refusal.is_service_draining() {
                    if let CodexError::ProviderRequest {
                        message,
                        reason,
                        data,
                        ..
                    } = &mut refusal
                    {
                        *message = crate::rate_limits::reading::usage_status(message)
                            .unwrap_or("Codex refused the usage check.")
                            .to_owned();
                        *reason = None;
                        *data = None;
                    }
                } else if self.shared.events.is_private() || is_private_method(method) {
                    refusal.remove_private_detail(self.shared.events.is_private());
                }
                if let CodexError::ProviderRequest { message, .. } = &refusal
                    && refusal.is_service_draining()
                {
                    self.shared.events.service_draining(message);
                }
                Err(refusal)
            }
            // The close dropped every waiting request's sender.
            Err(_closed) => Err(CodexError::Unanswered {
                method: method.to_owned(),
                cause: CodexUnansweredCause::ConnectionClosed {
                    reason: self.shared.close_reason(),
                },
            }),
        }
    }
}

// Account identity, sign-in material and configuration can all contain
// credentials. A provider refusal can echo them anywhere in its payload.
fn is_private_method(method: &str) -> bool {
    method.starts_with("account/login/")
        || method == ACCOUNT_RATE_LIMITS_READ_METHOD
        || method.starts_with(ACCOUNT_READ_METHOD)
        || method.starts_with(CONFIG_READ_METHOD)
        || matches!(
            method,
            ACCOUNT_LOGOUT_METHOD | CONFIG_REQUIREMENTS_READ_METHOD | MCP_SERVER_OAUTH_LOGIN_METHOD
        )
}

// Classify both notifications and pending replies before raw recording.
// The mixed timeline also carries speech from the realtime channel.
fn permits_recording(method: &str) -> bool {
    !method.starts_with("account/")
        && !method.starts_with("config/")
        && !crate::realtime::is_realtime_method(method)
        && method != THREAD_TIMELINE_LIST_METHOD
        && method != MCP_SERVER_OAUTH_LOGIN_COMPLETED_METHOD
        && !is_private_method(method)
}

/// Reads `json`, text the service sent, into `Shape` when it is a JSON object, and `None`
/// otherwise: serde would read an array into a struct by position, so anything but an object, or
/// an object whose members do not read as `Shape` names them, is none.
pub(crate) fn read_codex_object<Shape: DeserializeOwned>(json: &str) -> Option<Shape> {
    let text = decode_inbound_json(json.as_bytes());
    if !is_json_object_text(&text) {
        return None;
    }
    serde_json::from_str(&text).ok()
}

/// The failure of a `method` reply the driver cannot read or that holds what Codex never sends, a
/// `CodexError::Transport`.
pub(crate) fn unreadable_reply(method: &str) -> CodexError {
    CodexError::Transport {
        detail: unreadable_reply_detail(method),
        cause: None,
    }
}

/// Keep a decoding failure's category and location without quoting private reply contents.
pub(crate) fn unreadable_json_reply(method: &str, error: serde_json::Error) -> CodexError {
    CodexError::transport_failure(
        unreadable_reply_detail(method),
        StoredJsonFault::from(error),
    )
}

/// The public failure description for a reply that could not be read.
pub(crate) fn unreadable_reply_detail(method: &str) -> String {
    format!("Codex's \"{method}\" reply could not be read.")
}

/// The cursors one paged read was handed, so a page naming any of them again, which would page
/// forever, fails.
#[derive(Default)]
pub(crate) struct CodexPageCursors(HashSet<String>);

impl CodexPageCursors {
    /// The cursor of the page after one `method` answered: `None` where the page names none,
    /// which ends the paging. Fails with `CodexError::Transport` where the page names a cursor an
    /// earlier page of the read already named.
    pub(crate) fn next(
        &mut self,
        method: &str,
        next: Option<String>,
    ) -> Result<Option<String>, CodexError> {
        let Some(next) = next.filter(|next| !next.is_empty()) else {
            return Ok(None);
        };
        if !self.0.insert(next.clone()) {
            return Err(CodexError::Transport {
                detail: format!(
                    "The Codex app-server \"{method}\" reply named a cursor an earlier page named."
                ),
                cause: None,
            });
        }
        Ok(Some(next))
    }
}

/// Reads `member`, a raw member the service sent, as text: `None` where it is not a string or is
/// blank.
pub(crate) fn read_codex_given_text(member: &RawValue) -> Option<String> {
    serde_json::from_str::<String>(member.get())
        .ok()
        .filter(|text| !text.trim().is_empty())
}

impl ConnectionShared {
    fn lock_state(&self) -> MutexGuard<'_, ConnectionState> {
        lock(&self.state)
    }

    fn close_reason(&self) -> String {
        self.lock_state()
            .close_reason
            .clone()
            .unwrap_or_else(|| "it closed".to_owned())
    }

    // A classified ordinary item or history page can still carry a spoken handoff.
    async fn record(&self, bytes: &[u8], text: &str) {
        if let Some(raw_messages) = &self.raw_messages
            && raw_messages
                .port()
                .is_some_and(|recorder| recorder.is_recording())
            && !crate::realtime::contains_handoff(text)
        {
            record_raw_provider_message(raw_messages, || DESCRIPTOR.provider_id(), bytes).await;
        }
    }

    // Marks the connection closed with `reason`: every waiting request's sender is dropped, which
    // leaves sent requests unanswered, and every held ask is reported let go of. Answers whether
    // this call closed it.
    fn mark_closed(&self, reason: &str) -> bool {
        self.close_locked(self.lock_state(), reason)
    }

    // No new write or intake can pass the transition. Wake waiters only after
    // releasing the state lock, since their callbacks can use this connection.
    fn close_locked(&self, mut state: MutexGuard<'_, ConnectionState>, reason: &str) -> bool {
        if state.close_reason.is_some() {
            return false;
        }
        state.close_reason = Some(reason.to_owned());
        state.answering.clear();
        state.automatic.clear();
        let pending = std::mem::take(&mut state.pending);
        let held = std::mem::take(&mut state.held);
        drop(state);
        self.retired.cancel();
        drop(pending);
        let dropped: Vec<_> = held
            .into_iter()
            .map(|(request_id, held)| read_dropped_request(request_id, &held))
            .collect();
        if !dropped.is_empty() {
            self.events.held_requests_dropped(dropped);
        }
        true
    }

    // The socket closed: a close the daemon did not ask for is a drop.
    fn handle_socket_closed(&self, reason: &str) {
        self.fail_locked(self.lock_state(), reason);
    }

    fn fail_locked(&self, state: MutexGuard<'_, ConnectionState>, reason: &str) {
        if self.close_locked(state, reason) {
            self.events.dropped(reason);
        }
    }
}

impl Drop for CodexAppServerConnection {
    fn drop(&mut self) {
        // Held asks are withdrawn as on a close; the reader's end drops the socket's halves.
        self.shared
            .mark_closed("the daemon let go of the connection");
        self.reader.abort();
    }
}

impl ServiceMessageWriter for CodexServiceSocketSender {
    fn sent_message_byte_limit(&self) -> usize {
        CodexServiceSocketSender::sent_message_byte_limit(self)
    }

    fn send_text<'call>(
        &'call mut self,
        method: &'call str,
        text: String,
        queued: &'call AtomicBool,
    ) -> BoxFuture<'call, Result<(), CodexError>> {
        Box::pin(CodexServiceSocketSender::send_text(
            self, method, text, queued,
        ))
    }

    fn close(self: Box<Self>) -> BoxFuture<'static, Result<(), CodexError>> {
        Box::pin(CodexServiceSocketSender::close(*self))
    }
}

impl ServiceMessageReader for CodexServiceSocketReceiver {
    fn receive(&mut self) -> BoxFuture<'_, Result<CodexSocketEvent, CodexError>> {
        Box::pin(CodexServiceSocketReceiver::receive(self))
    }
}

// Whether `text` holds a JSON object, by its first byte past JSON's whitespace.
fn is_json_object_text(text: &str) -> bool {
    text.trim_start_matches([' ', '\t', '\n', '\r'])
        .starts_with('{')
}

// One member read as `Member`, `None` when absent or of another type.
fn read_member<Member: DeserializeOwned>(raw: Option<&RawValue>) -> Option<Member> {
    raw.and_then(|raw| serde_json::from_str(raw.get()).ok())
}

#[cfg(test)]
mod tests;
