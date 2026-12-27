//! The raw copy of a tool server's replies: each reply to a request the client reads raw is kept
//! by its request id, as the server wrote it, below rmcp's typed decoding, whose result union reads
//! a 2025-11-25 reply as a newer shape and drops what that shape lacks (`capabilities.tasks`,
//! `execution.taskSupport`, a task's `ttl` and `pollInterval`).
//!
//! - Only a reply some caller waits to read raw is kept: the client's own requests (rmcp's
//!   `CustomRequest`), `tools/call` and `initialize`, each noted as it is sent.
//! - The stdio tee and the HTTP client both feed it, before rmcp sees the reply, so a reply is
//!   kept before the call waiting on it resolves; both hand rmcp the same repaired text they keep,
//!   so a lone surrogate escape a server writes never fails rmcp's own read of the message.
//! - The transport also drops the client's answer to a server request detached from a closing
//!   connection, so the server never reads an answer the person did not give.

use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, ready};

use futures::future::Either;
use rmcp::RoleClient;
use rmcp::model::{
    ClientJsonRpcMessage, ClientNotification, ClientRequest, CustomRequest, ProtocolVersion,
    RequestId, TASKS_EXTENSION_ID,
};
use rmcp::transport::Transport;
use rmcp::transport::async_rw::DEFAULT_MAX_LINE_LENGTH;
use serde_json::Value;
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::output_tail::OUTPUT_CHUNK_BYTES;
use tokio::io::{AsyncRead, ReadBuf};

use crate::client::connection::InitializedTasks;

/// The method of the one request rmcp sends itself whose reply the client reads raw.
const INITIALIZE_METHOD: &str = "initialize";

/// The replies the client reads raw, shared by a connection's transport and its calls.
#[derive(Clone, Default)]
pub(super) struct RawReplyCopy {
    replies: Arc<Mutex<RawReplies>>,
    /// The HTTP worker may renew its session without another connection opening.
    http_initialize: Option<Arc<OnceLock<InitializedTasks>>>,
}

#[derive(Default)]
struct RawReplies {
    /// Each request whose reply is to be kept, with its method.
    awaited: HashMap<RequestId, String>,
    /// Each kept reply, the whole message as the server wrote it, with its request's method.
    kept: HashMap<RequestId, (String, Value)>,
}

/// The ids of the server's requests detached from a closing connection, each until the client's
/// answer to it is dropped; shared by the connection's handler and its transport.
pub(super) type DetachedRequests = Arc<Mutex<HashSet<RequestId>>>;

/// A transport that notes each request it sends in the connection's raw copy, around the
/// transport that carries it, and drops the answer to each detached request.
pub(super) struct RawCopyTransport<T> {
    pub(super) inner: T,
    pub(super) raw: RawReplyCopy,
    pub(super) detached: DetachedRequests,
}

/// A stdio server's standard output as rmcp reads it, one whole line at a time: each line repaired
/// as text a provider sends is, kept in the raw copy, and handed on with its newline. A line past
/// rmcp's own line bound of 16 MiB, its newline counted as rmcp counts it, is dropped, since rmcp
/// drops it too.
pub(super) struct RawLineTee<R> {
    inner: R,
    raw: RawReplyCopy,
    /// The line read so far.
    line: Vec<u8>,
    is_discarding: bool,
    /// Repaired lines not yet handed on, from `handed_on`.
    pending: Vec<u8>,
    handed_on: usize,
    is_ended: bool,
}

impl RawReplyCopy {
    /// HTTP serializes the fallback handshake after its worker recognizes the request.
    pub(super) fn for_http() -> Self {
        Self {
            http_initialize: Some(Arc::default()),
            ..Self::default()
        }
    }

    /// The worker reuses the initialize id. Only this POST may answer it, even if a
    /// stream for the previous session is still active.
    pub(super) fn for_initialize(message: &ClientJsonRpcMessage) -> Option<Self> {
        let ClientJsonRpcMessage::Request(request) = message else {
            return None;
        };
        if !matches!(request.request, ClientRequest::InitializeRequest(_)) {
            return None;
        }
        let copy = Self::default();
        copy.note_sent(message);
        Some(copy)
    }

    /// Pin the original handshake and compare every replacement before rmcp can replay work.
    pub(super) fn accept_http_initialize(&self, tasks: &InitializedTasks) -> bool {
        let Some(original) = &self.http_initialize else {
            return false;
        };
        original.get_or_init(|| tasks.clone()) == tasks
    }

    fn note_sent(&self, message: &ClientJsonRpcMessage) {
        // Dropping a request can race its queued send. The cancellation follows
        // that send in rmcp's queue, so retire the id even if it was registered late.
        if let ClientJsonRpcMessage::Notification(notification) = message
            && let ClientNotification::CancelledNotification(cancel) = &notification.notification
            && let Some(id) = &cancel.params.request_id
        {
            drop(self.take(id));
            return;
        }
        let ClientJsonRpcMessage::Request(request) = message else {
            return;
        };
        let method = if let ClientRequest::CustomRequest(custom) = &request.request {
            custom.method.as_str()
        } else if self.http_initialize.is_none()
            && matches!(request.request, ClientRequest::InitializeRequest(_))
        {
            INITIALIZE_METHOD
        } else if matches!(request.request, ClientRequest::CallToolRequest(_)) {
            "tools/call"
        } else {
            return;
        };
        lock(&self.replies)
            .awaited
            .insert(request.id.clone(), method.to_owned());
    }

    /// Keeps the reply the repaired `text` holds when its request is awaited; any other text is
    /// passed over.
    pub(super) fn keep_text(&self, text: &str) {
        if lock(&self.replies).awaited.is_empty() {
            return;
        }
        if let Ok(message) = serde_json::from_str::<Value>(text) {
            self.keep_message(message);
        }
    }

    /// Keeps `message` when it is the reply to an awaited request.
    fn keep_message(&self, message: Value) {
        let is_reply = message.get("result").is_some() || message.get("error").is_some();
        let Some(id) = message
            .get("id")
            .filter(|_| is_reply)
            .and_then(|id| serde_json::from_value::<RequestId>(id.clone()).ok())
        else {
            return;
        };
        let mut replies = lock(&self.replies);
        if let Some(method) = replies.awaited.remove(&id) {
            replies.kept.insert(id, (method, message));
        }
    }

    /// The kept reply to request `id`, taken out of the copy; `None` when none came.
    pub(super) fn take(&self, id: &RequestId) -> Option<Value> {
        let mut replies = lock(&self.replies);
        replies.awaited.remove(id);
        replies.kept.remove(id).map(|(_, message)| message)
    }

    /// HTTP already checked the handshake. Stdio has just one initialize response.
    pub(super) fn initialized_tasks(&self, version: &ProtocolVersion) -> Option<InitializedTasks> {
        if let Some(original) = &self.http_initialize {
            return original.get().cloned();
        }
        let mut replies = lock(&self.replies);
        let id = replies
            .kept
            .iter()
            .find(|(_, (kept_method, _))| kept_method == INITIALIZE_METHOD)
            .map(|(id, _)| id.clone())?;
        let (_, reply) = replies.kept.remove(&id)?;
        Some(InitializedTasks::read(version, &reply))
    }
}

/// Translate rmcp's task extension only when writing the fallback handshake.
/// The empty capability declares a requester with no inbound task operations.
pub(super) fn declare_legacy_tasks(message: &mut ClientJsonRpcMessage) {
    let ClientJsonRpcMessage::Request(request) = message else {
        return;
    };
    let ClientRequest::InitializeRequest(initialize) = &mut request.request else {
        return;
    };
    if initialize.params.protocol_version != ProtocolVersion::V_2025_11_25 {
        return;
    }
    let capabilities = &mut initialize.params.capabilities;
    let Some(extensions) = &mut capabilities.extensions else {
        return;
    };
    if extensions.remove(TASKS_EXTENSION_ID).is_none() {
        return;
    }
    if extensions.is_empty() {
        capabilities.extensions = None;
    }
    let mut params = serde_json::to_value(&initialize.params)
        .expect("initialize parameters contain only JSON fields");
    params["capabilities"]["tasks"] = serde_json::json!({});
    let mut legacy = CustomRequest::new(INITIALIZE_METHOD, Some(params));
    legacy.extensions = std::mem::take(&mut initialize.extensions);
    request.request = ClientRequest::CustomRequest(legacy);
}

impl<T: Transport<RoleClient>> Transport<RoleClient> for RawCopyTransport<T> {
    type Error = T::Error;

    fn send(
        &mut self,
        mut item: ClientJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let answered_id = match &item {
            ClientJsonRpcMessage::Response(response) => Some(&response.id),
            ClientJsonRpcMessage::Error(error) => error.id.as_ref(),
            ClientJsonRpcMessage::Request(_) | ClientJsonRpcMessage::Notification(_) => None,
        };
        // A detached request's answer is dropped, its id with it, so the set never grows.
        if answered_id.is_some_and(|id| lock(&self.detached).remove(id)) {
            return Either::Left(std::future::ready(Ok(())));
        }
        self.raw.note_sent(&item);
        if self.raw.http_initialize.is_none() {
            declare_legacy_tasks(&mut item);
        }
        Either::Right(self.inner.send(item))
    }

    fn receive(
        &mut self,
    ) -> impl Future<Output = Option<rmcp::model::ServerJsonRpcMessage>> + Send {
        self.inner.receive()
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

/// The byte order mark rmcp strips from the start of a line before it reads it.
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

impl<R> RawLineTee<R> {
    /// A tee over `inner` feeding `raw`.
    pub(super) fn new(inner: R, raw: RawReplyCopy) -> Self {
        Self {
            inner,
            raw,
            line: Vec::new(),
            is_discarding: false,
            pending: Vec::new(),
            handed_on: 0,
            is_ended: false,
        }
    }

    fn offer(&mut self, bytes: &[u8]) {
        for piece in bytes.split_inclusive(|byte| *byte == b'\n') {
            let (body, is_line_end) = match piece.split_last() {
                Some((b'\n', body)) => (body, true),
                _ => (piece, false),
            };
            if !self.is_discarding {
                if self.line.len() + piece.len() > DEFAULT_MAX_LINE_LENGTH {
                    tracing::warn!("a tool server wrote a line past the client's bound; dropped");
                    self.line.clear();
                    self.is_discarding = true;
                } else {
                    self.line.extend_from_slice(body);
                }
            }
            if is_line_end {
                if !self.is_discarding {
                    self.hand_on_line(true);
                }
                self.line.clear();
                self.is_discarding = false;
            }
        }
    }

    // Repairs the line read so far, keeps it in the raw copy and queues it for rmcp.
    fn hand_on_line(&mut self, is_line_end: bool) {
        let line = self.line.strip_prefix(UTF8_BOM).unwrap_or(&self.line);
        let text = decode_inbound_json(line);
        self.raw.keep_text(&text);
        self.pending.extend_from_slice(text.as_bytes());
        if is_line_end {
            self.pending.push(b'\n');
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for RawLineTee<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let tee = self.get_mut();
        loop {
            if tee.handed_on < tee.pending.len() {
                let waiting = &tee.pending[tee.handed_on..];
                let count = waiting.len().min(buffer.remaining());
                buffer.put_slice(&waiting[..count]);
                tee.handed_on += count;
                if tee.handed_on == tee.pending.len() {
                    tee.pending.clear();
                    tee.handed_on = 0;
                }
                return Poll::Ready(Ok(()));
            }
            if tee.is_ended {
                return Poll::Ready(Ok(()));
            }
            let mut chunk = [0_u8; OUTPUT_CHUNK_BYTES];
            let mut read = ReadBuf::new(&mut chunk);
            ready!(Pin::new(&mut tee.inner).poll_read(context, &mut read))?;
            if read.filled().is_empty() {
                // The output ended: a last line without its newline is handed on as it stands.
                if !tee.is_discarding && !tee.line.is_empty() {
                    tee.hand_on_line(false);
                }
                tee.is_ended = true;
            } else {
                tee.offer(read.filled());
            }
        }
    }
}
