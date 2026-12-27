//! The desktop's Node-API addon, loaded in its client helper: one connection to the daemon, one
//! generic call and one generic subscribe that check a request against its method's contract
//! before it is sent, a pane's typing into a shell, the link's state as it changes, and the wait
//! for a daemon that is starting; and, for main, the client's one ending of the daemon's process,
//! the bounds a start waits within, a started process's identity and where the service's status
//! file is.
//! Every failure reaches JavaScript in the wire's own error shape, so the page branches on
//! `data.type` whether the daemon or this addon refused.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt as _;
use napi::Env;
use napi::bindgen_prelude::{AsyncBlock, AsyncBlockBuilder, Buffer, Promise};
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi_derive::napi;
use serde_json::Value;
use sidekicks_client::DAEMON_FLUSH_WAIT;
use sidekicks_client::daemon_connection::{ConnectionState, DaemonConnection};
use sidekicks_client::daemon_ending::{
    DaemonEndingError, DaemonEndingTerms, end_unanswered_process, finish_idle_restart,
    open_idle_restart,
};
use sidekicks_client::error::ClientError;
use sidekicks_client::terminal_write::{PaneWrite, ShellInput, ShellTarget, WriteNotice};
use sidekicks_client::transport::json_rpc::{CallScope, JsonRpcClient, RawReply, RawRequest};
use sidekicks_client::transport::subscription::Subscription;
use sidekicks_client::untyped_call;
use sidekicks_contracts::daemon::idle_restart::DaemonIdleRestartSubscribe;
use sidekicks_contracts::daemon::service_status::DaemonCannotStart;
use sidekicks_contracts::jsonrpc::message::JsonRpcError;
use sidekicks_contracts::jsonrpc::streaming::SubscriptionId;
use sidekicks_contracts::method::Method;
use sidekicks_contracts::process_identity::ProcessIdentity;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::terminal::TerminalId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::integer::{MAX_SAFE_INTEGER, SafeInt};
use sidekicks_platforms::{ChildEnd, PinnedProcess, pin_identified_process, process_identity};
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use self::daemon_requests::DaemonRequestOutcome;

mod daemon_requests;
mod instance;
mod machine;

pub use instance::{DaemonInstance, LoginAgentAction};

/// How long a quit, a stop or a restart waits for the daemon's answer to `daemon.flush`, in
/// milliseconds, before it goes ahead without it.
#[napi]
pub const DAEMON_FLUSH_WAIT_MS: u32 = millis(DAEMON_FLUSH_WAIT);

/// A reply's or a daemon's request's JSON text and the attachments its `{"$bytes": n}`
/// placeholders index.
#[napi(object)]
pub struct WireReply {
    /// The JSON text.
    pub json: String,
    /// The attachments, in placeholder order.
    pub attachments: Vec<Buffer>,
}

/// A call's outcome: its reply, its error in the wire's shape (`code`, `message`, `data`), or the
/// refusal of the client's own check, which sent nothing.
#[napi(object)]
pub struct CallOutcome {
    /// The reply, when the call succeeded.
    pub reply: Option<WireReply>,
    /// The error, when the call was sent and failed.
    pub error: Option<Value>,
    /// Why the client's check of the request against its method's contract refused it, in the
    /// wire's shape, when it did: nothing was sent.
    pub unsent_refusal: Option<Value>,
}

/// A connect's outcome: the connection and the daemon's answer to its handshake, or its error in
/// the wire's shape, with why the service cannot start where the failure says.
#[napi(object, object_from_js = false)]
pub struct ConnectOutcome {
    /// The connection, when the handshake completed.
    pub client: Option<DaemonClient>,
    /// The daemon's `ConnectionInitializeResponse`, when the handshake completed; a connection
    /// whose answer is not `compatible` serves reads alone.
    pub initialize_response: Option<Value>,
    /// The process verified on this link before replay.
    pub verified_process: Option<Value>,
    /// A desktop observing another release cannot use ordinary calls on this link.
    pub restart_only: bool,
    /// The scheduler and answering process agreed on an app launch.
    pub verified_launch: bool,
    /// The error, when it failed.
    pub error: Option<Value>,
    /// Only the local client's socket lookup can establish that no listener exists.
    pub is_not_listening: bool,
    /// The `DaemonCannotStart` the failure means, when it means one: no token file to present.
    pub cannot_start: Option<Value>,
}

/// A subscribe's outcome: the stream's id and its acknowledgment, its error in the wire's shape, or
/// the refusal of the client's own check, which sent nothing.
#[napi(object)]
pub struct SubscribeOutcome {
    /// The id `cancel_stream` takes, when the subscribe succeeded.
    pub stream_id: Option<u32>,
    /// The acknowledgment, when the subscribe succeeded.
    pub acknowledgment: Option<WireReply>,
    /// The error, when the subscribe was sent and failed.
    pub error: Option<Value>,
    /// Why the client's check of the request against its method's contract refused it, in the
    /// wire's shape, when it did: nothing was sent.
    pub unsent_refusal: Option<Value>,
}

/// One event of a stream: a value, or its end, with the error it ended for when it failed.
#[napi(object)]
pub struct StreamEvent {
    /// A value the stream carried.
    pub value: Option<WireReply>,
    /// Whether the stream ended; no event follows.
    pub is_end: bool,
    /// The error the stream ended for, in the wire's shape.
    pub error: Option<Value>,
}

/// What a pane's input is told of one of its writes: refused, with the error in the wire's shape,
/// or taken, with no error, for its first write and for the first after a refusal.
#[napi(object)]
pub struct ShellWriteNotice {
    /// The error, when the write was refused.
    pub error: Option<Value>,
}

/// A write a pane's input handed back at its close, to go again on the pane's next input: typed
/// keys, or text of a paste, which goes with its paste's id as part of that one paste.
#[napi(object)]
pub struct UnsentShellWrite {
    /// The keys, or the paste's text.
    pub data: String,
    /// The paste the text belongs to; none for keys.
    pub paste: Option<UnsentPastePart>,
}

/// The paste handed-back text belongs to.
#[napi(object)]
pub struct UnsentPastePart {
    /// The paste's id, minted where it was pasted.
    pub paste_id: String,
    /// The first part's zero-based index in this paste.
    pub part_index: i64,
    /// Whether the text runs to the paste's end.
    pub is_last_part: bool,
}

/// The connection to the daemon the client helper holds.
#[napi]
pub struct DaemonClient {
    /// Stops a machine view independently of the local socket.
    selection: tokio::sync::Mutex<Option<tokio_util::sync::DropGuard>>,
    /// The typed client over the connection's link.
    client: JsonRpcClient,
    /// The connection, taken out once by `close`.
    connection: tokio::sync::Mutex<Option<DaemonConnection>>,
    /// The cancel of each call the page may still cancel, by the page's call id.
    calls: Arc<Mutex<HashMap<u32, CancellationToken>>>,
    /// The cancel of each open stream, by the id the addon gave it; a stream leaves it as it ends.
    streams: Arc<Mutex<HashMap<u32, CancellationToken>>>,
    /// The id the next stream takes.
    next_stream_id: AtomicU32,
}

/// What main asks the daemon before the client ends its process.
#[napi(string_enum = "lowercase")]
pub enum DaemonEndingRequest {
    /// `daemon.stop`.
    Stop,
    /// `daemon.restart`; main starts the daemon again once it has ended.
    Restart,
}

/// Which end took effect.
#[napi(string_enum = "camelCase")]
pub enum DaemonEnded {
    /// Nothing answered at the daemon's socket: no daemon was running.
    NotRunning,
    /// A daemon repairing its database file took the request on the link it refused.
    StoppedWhileRepairing,
    /// The daemon's process ended by itself within the drain bound.
    Exited,
    /// The daemon's process ended on the terminate signal.
    Stopped,
    /// The daemon's process was killed once its grace passed.
    Killed,
    /// The process the daemon ran as is not running now, so nothing was signaled.
    ProcessNotFound,
}

/// An ending's outcome: which end took effect, or its error in the wire's shape.
#[napi(object)]
pub struct DaemonEndingOutcome {
    /// The end, when the ending succeeded.
    pub end: Option<DaemonEnded>,
    /// The observed stop of this instance, for resuming after a restore.
    pub manual_stop: Option<String>,
    /// The error, when it failed.
    pub error: Option<Value>,
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Node-API hands a JavaScript string to the addon as an owned String"
)]
#[napi]
impl DaemonClient {
    /// Hands the daemon's `method` requests to `on_request`, whose outcome goes back to the daemon
    /// under the request's id; a method with no answer handed over is answered with
    /// method-not-found, and a request `on_request` cannot answer with an internal error.
    // The type is spelled whole, as the binding generator reads a callback's types from it.
    #[napi(catch_unwind)]
    pub fn answer_daemon_requests(
        &self,
        method: String,
        on_request: ThreadsafeFunction<
            WireReply,
            Promise<DaemonRequestOutcome>,
            WireReply,
            napi::Status,
            false,
        >,
    ) {
        self.client
            .answer_daemon_requests_raw(&method, daemon_requests::answer_through(on_request));
    }

    /// Calls `method` with `params_json` and its attachments, after checking the params against the
    /// method's contract; `call_id` is the page's own, for `cancel_call`, which reaches the call as
    /// soon as this returns. A refused check answers as the outcome's `unsent_refusal`, sending
    /// nothing. A read with `current_link_only` ends with its socket even if still queued.
    #[napi(catch_unwind)]
    pub fn call(
        &self,
        env: Env,
        call_id: u32,
        method: String,
        params_json: String,
        attachments: Vec<Buffer>,
        current_link_only: Option<bool>,
    ) -> napi::Result<AsyncBlock<CallOutcome>> {
        let checked = checked_request(&method, params_json, attachments, false);
        let answer = checked.map(|request| {
            let cancel = CancellationToken::new();
            lock(&self.calls).insert(call_id, cancel.clone());
            let scope = if current_link_only == Some(true) {
                CallScope::CurrentLink
            } else {
                CallScope::Client
            };
            self.client.call_raw(scope, request, &cancel)
        });
        let calls = Arc::clone(&self.calls);
        AsyncBlockBuilder::new(async move {
            let outcome = match answer {
                Err(refusal) => CallOutcome {
                    reply: None,
                    error: None,
                    unsent_refusal: Some(refusal),
                },
                Ok(answer) => {
                    let answer = answer.await;
                    lock(&calls).remove(&call_id);
                    match answer {
                        Ok(reply) => CallOutcome {
                            reply: Some(wire_reply(reply)),
                            error: None,
                            unsent_refusal: None,
                        },
                        Err(error) => CallOutcome {
                            reply: None,
                            error: Some(wire_error(&error)),
                            unsent_refusal: None,
                        },
                    }
                }
            };
            Ok(outcome)
        })
        .build(&env)
    }

    /// Cancels the call the page numbered `call_id`: one still held settles canceled with nothing
    /// sent, and one in flight asks the daemon to stop it and settles from its answer.
    #[napi(catch_unwind)]
    pub fn cancel_call(&self, call_id: u32) {
        if let Some(cancel) = lock(&self.calls).get(&call_id) {
            cancel.cancel();
        }
    }

    /// Opens a subscription to `method` after checking its params; each value and the end go to
    /// `on_event`, the next value taken only once the page's callback returned. A refused check
    /// answers as the outcome's `unsent_refusal`, sending nothing. Only an idle restart
    /// needs the identity from the selected service's status.
    #[napi]
    pub async fn subscribe(
        &self,
        method: String,
        params_json: String,
        attachments: Vec<Buffer>,
        on_event: ThreadsafeFunction<StreamEvent, (), StreamEvent, napi::Status, false>,
        restart_identity: Option<String>,
    ) -> SubscribeOutcome {
        let request = match checked_request(&method, params_json, attachments, true) {
            Ok(request) => request,
            Err(refusal) => {
                return SubscribeOutcome {
                    stream_id: None,
                    acknowledgment: None,
                    error: None,
                    unsent_refusal: Some(refusal),
                };
            }
        };
        let opened = if request.descriptor.method == DaemonIdleRestartSubscribe::DESCRIPTOR.method {
            match serde_json::from_str::<ProcessIdentity>(
                restart_identity.as_deref().unwrap_or_default(),
            ) {
                Ok(identity) => {
                    let params = request
                        .params
                        .as_ref()
                        .expect("a checked subscription has params");
                    match serde_json::from_str(params.get()) {
                        Ok(params) => open_idle_restart(&self.client, &identity, &params)
                            .await
                            .map_err(|error| ending_error(&error)),
                        Err(error) => Err(wire_value(&JsonRpcError::internal(error.to_string()))),
                    }
                }
                Err(error) => Err(ending_error(&DaemonEndingError::Identity(error))),
            }
        } else {
            self.client
                .subscribe_raw(request)
                .await
                .map_err(|error| wire_error(&error))
        };
        let (acknowledgment, subscription) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                return SubscribeOutcome {
                    stream_id: None,
                    acknowledgment: None,
                    error: Some(error),
                    unsent_refusal: None,
                };
            }
        };
        let stream_id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        lock(&self.streams).insert(stream_id, cancel.clone());
        let streams = Arc::clone(&self.streams);
        tokio::spawn(async move {
            forward_stream(subscription, on_event, cancel).await;
            lock(&streams).remove(&stream_id);
        });
        SubscribeOutcome {
            stream_id: Some(stream_id),
            acknowledgment: Some(wire_reply(acknowledgment)),
            error: None,
            unsent_refusal: None,
        }
    }

    /// Cancels the stream `stream_id` on the daemon; its end event follows.
    #[napi(catch_unwind)]
    pub fn cancel_stream(&self, stream_id: u32) {
        if let Some(cancel) = lock(&self.streams).remove(&stream_id) {
            cancel.cancel();
        }
    }

    /// Opens a pane's input to one shell, on the one queue this connection holds for that shell,
    /// which every pane's input to it shares; what the pane is told of its writes goes to
    /// `on_notice` until the input is closed. Fails when an id is malformed. It runs inside the
    /// addon's runtime, which every write's answer is awaited on.
    #[napi(catch_unwind, async_runtime)]
    pub fn open_shell_input(
        &self,
        session_id: String,
        terminal_id: String,
        output_subscription_id: String,
        on_notice: ThreadsafeFunction<ShellWriteNotice, (), ShellWriteNotice, napi::Status, false>,
    ) -> napi::Result<ShellInputHandle> {
        let target = ShellTarget {
            session_id: SessionId::new(&session_id)
                .map_err(|error| napi::Error::from_reason(format!("session id: {error}")))?,
            terminal_id: TerminalId::new(terminal_id)
                .ok_or_else(|| napi::Error::from_reason("the terminal id is malformed"))?,
            output_subscription_id: SubscriptionId::new(&output_subscription_id)
                .map_err(|error| napi::Error::from_reason(format!("subscription id: {error}")))?,
        };
        let (input, mut notices) = ShellInput::open(&self.client, target);
        // Ends once the input is closed or finished, which drops every sender of its notices.
        tokio::spawn(async move {
            while let Some(notice) = notices.recv().await {
                let notice = ShellWriteNotice {
                    error: match notice {
                        WriteNotice::Refused(failure) => Some(wire_error(&failure)),
                        WriteNotice::Taken => None,
                    },
                };
                // A pane that no longer takes its notices is gone, and so is anyone to tell.
                if on_notice.call_async(notice).await.is_err() {
                    break;
                }
            }
        });
        Ok(ShellInputHandle {
            input: Mutex::new(Some(input)),
        })
    }

    /// Starts the reconnect schedule again once the connection is down.
    #[napi(catch_unwind)]
    pub fn retry(&self) {
        if let Ok(connection) = self.connection.try_lock()
            && let Some(connection) = connection.as_ref()
        {
            connection.retry();
        }
    }

    /// Closes the connection; every call still waiting settles `connection.unavailable` and every
    /// stream ends.
    #[napi]
    pub async fn close(&self) {
        drop(self.selection.lock().await.take());
        if let Some(connection) = self.connection.lock().await.take() {
            connection.close().await;
        }
    }
}

/// A pane's input to one shell.
#[napi]
pub struct ShellInputHandle {
    /// The pane's handle onto the shell's queue, which every pane's input to that shell over this
    /// connection shares; taken out once by `close` or `finish`.
    input: Mutex<Option<ShellInput>>,
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Node-API hands a JavaScript string to the addon as an owned String"
)]
#[napi]
impl ShellInputHandle {
    /// Types `keys` into the shell, in order with every earlier key and paste of every pane;
    /// nothing once closed.
    #[napi(catch_unwind)]
    pub fn type_keys(&self, keys: String) {
        if let Some(input) = lock(&self.input).as_ref() {
            input.type_keys(&keys);
        }
    }

    /// Pastes `text` into the shell as one paste, in order with every earlier key and paste of
    /// every pane; nothing once closed.
    #[napi(catch_unwind)]
    pub fn paste(&self, text: String) {
        if let Some(input) = lock(&self.input).as_ref() {
            input.paste(text);
        }
    }

    /// Queues the writes another input of the pane handed back at its close, ahead of anything
    /// typed into this one after, each as it was; nothing once closed. Fails, queuing none, when a
    /// paste's id is not a UUID.
    #[napi(catch_unwind)]
    pub fn resubmit(&self, writes: Vec<UnsentShellWrite>) -> napi::Result<()> {
        let writes = writes
            .into_iter()
            .map(pane_write)
            .collect::<napi::Result<Vec<_>>>()?;
        if let Some(input) = lock(&self.input).as_ref() {
            input.resubmit(writes);
        }
        Ok(())
    }

    /// Closes the input, for its output stream's end or its pane's close: what it queued is sent
    /// no more, and once each write it sent is answered, as its shell's or its connection's end
    /// also answers it, it hands back, oldest first, those the daemon refused because the stream
    /// had ended, then what it had not sent; `on_notice` hears each answer until then and nothing
    /// after. Nothing once closed.
    #[napi]
    pub async fn close(&self) -> Vec<UnsentShellWrite> {
        let input = lock(&self.input).take();
        match input {
            Some(input) => input
                .close()
                .await
                .into_iter()
                .map(unsent_shell_write)
                .collect(),
            None => Vec::new(),
        }
    }

    /// Ends the input and lets everything it queued leave, in order and each paste whole; answers
    /// once every write it sent is answered, until when its output stream must stay open. Nothing
    /// once closed.
    #[napi]
    pub async fn finish(&self) {
        let input = lock(&self.input).take();
        if let Some(input) = input {
            input.finish().await;
        }
    }
}

/// End the named daemon, giving an acknowledged idle restart the full drain
/// before signaling. An unresponsive process is signaled at once. A process that
/// is not running, or holds the id but is another, is never signaled. Answers which end took
/// effect, or the error in the wire's shape.
#[napi]
pub async fn end_daemon_process(
    process_identity_json: String,
    after_idle_restart: bool,
) -> DaemonEndingOutcome {
    let ended = async {
        let Some(process) = daemon_process(&process_identity_json)? else {
            return Ok(DaemonEnded::ProcessNotFound);
        };
        let terms = DaemonEndingTerms::default();
        if after_idle_restart {
            return finish_idle_restart(&terms, process)
                .await
                .map(|end| end.map_or(DaemonEnded::Exited, child_ended))
                .map_err(|error| ending_error(&error));
        }
        end_unanswered_process(&terms, process)
            .await
            .map(child_ended)
            .map_err(|error| ending_error(&error))
    };
    ending_outcome(ended.await, None)
}

/// Wait for an erasing service to exit on its own. A timeout leaves the erase running.
#[napi]
pub async fn wait_for_daemon_erase(process_identity_json: String) -> DaemonEndingOutcome {
    // The drain is followed by deleting the data folder, which can outlast a normal stop.
    const ERASE_EXIT_WAIT: Duration = Duration::from_secs(30);
    let exited = async {
        let Some(process) = daemon_process(&process_identity_json)? else {
            return Ok(DaemonEnded::ProcessNotFound);
        };
        tokio::time::timeout(ERASE_EXIT_WAIT, process.wait_for_end())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "The erase is still running."))
            .and_then(std::convert::identity)
            .map_err(|error| ending_error(&DaemonEndingError::Wait(error)))?;
        Ok(DaemonEnded::Exited)
    };
    ending_outcome(exited.await, None)
}

fn daemon_process(identity_json: &str) -> Result<Option<PinnedProcess>, Value> {
    let identity = serde_json::from_str::<ProcessIdentity>(identity_json)
        .map_err(|error| ending_error(&DaemonEndingError::Identity(error)))?;
    pin_identified_process(&identity).map_err(|error| ending_error(&DaemonEndingError::Pin(error)))
}

/// The identity of the process `process_id` names, as JSON `end_daemon_process` takes, or `None`
/// when no process holds the id; for a daemon main started, whose status it has not read. Fails
/// with the system's error.
#[napi(catch_unwind)]
pub fn read_process_identity(process_id: u32) -> napi::Result<Option<String>> {
    let identity = process_identity(process_id)
        .map_err(|error| napi::Error::from_reason(format!("process {process_id}: {error}")))?;
    Ok(identity.map(|identity| {
        serde_json::to_string(&identity).expect("a process identity writes as JSON")
    }))
}

/// A write the client's queue handed back, as JavaScript holds it.
fn unsent_shell_write(write: PaneWrite) -> UnsentShellWrite {
    match write {
        PaneWrite::Keys(data) => UnsentShellWrite { data, paste: None },
        PaneWrite::PastePart {
            data,
            paste_id,
            part_index,
            is_last_part,
        } => UnsentShellWrite {
            data,
            paste: Some(UnsentPastePart {
                paste_id: paste_id.as_str().to_owned(),
                part_index: part_index.into(),
                is_last_part,
            }),
        },
    }
}

/// A write resubmitted by the renderer. Reject invalid paste identifiers and positions.
fn pane_write(write: UnsentShellWrite) -> napi::Result<PaneWrite> {
    let Some(paste) = write.paste else {
        return Ok(PaneWrite::Keys(write.data));
    };
    let paste_id = ClientUuid::new(paste.paste_id)
        .map_err(|error| napi::Error::from_reason(format!("paste id: {error}")))?;
    let part_index = u64::try_from(paste.part_index)
        .ok()
        .and_then(SafeInt::<0>::new)
        .filter(|index| index.get() + write.data.len() as u64 <= MAX_SAFE_INTEGER)
        .ok_or_else(|| napi::Error::from_reason("invalid paste part index"))?;
    Ok(PaneWrite::PastePart {
        data: write.data,
        paste_id,
        part_index,
        is_last_part: paste.is_last_part,
    })
}

/// A connect's outcome for `connection`, whose state changes go to `on_state` from now on, until
/// the helper no longer takes them.
fn connected(
    connection: DaemonConnection,
    on_state: ThreadsafeFunction<Value, (), Value, napi::Status, false>,
) -> ConnectOutcome {
    let mut states = connection.state_changes();
    let initial = states.borrow_and_update().clone();
    let initialize_response = serde_json::to_value(initial.initialize_response.as_ref())
        .expect("a handshake's answer writes as JSON");
    let verified_process = initial
        .verified_process
        .map(|identity| serde_json::json!(identity));
    if initial.state != ConnectionState::Open {
        states.mark_changed();
    }
    tokio::spawn(async move {
        let mut last = initial.initialize_response;
        while states.changed().await.is_ok() {
            let status = states.borrow_and_update().clone();
            let change = match status.state {
                // A busy helper may miss the intervening loss. Even identical handshakes on
                // distinct sockets need a fresh process identity, unlike a quiet link's ping.
                ConnectionState::Open | ConnectionState::Quiet
                    if !Arc::ptr_eq(&last, &status.initialize_response) =>
                {
                    last = status.initialize_response;
                    serde_json::json!({ "reopened": {
                        "initializeResponse": last.as_ref(),
                        "verifiedProcess": status.verified_process,
                        "restartOnly":status.restart_only,
                        "verifiedLaunch":status.verified_launch,
                    } })
                }
                ConnectionState::Open => Value::from("open"),
                ConnectionState::Quiet => Value::from("quiet"),
                ConnectionState::Reconnecting { was_silent: false } => Value::from("reconnecting"),
                ConnectionState::Reconnecting { was_silent: true } => Value::from("silent"),
                ConnectionState::Down => Value::from("down"),
                ConnectionState::DeviceChanged => Value::from("deviceChanged"),
            };
            let status = on_state.call(change, ThreadsafeFunctionCallMode::NonBlocking);
            if status != napi::Status::Ok {
                break;
            }
        }
    });
    ConnectOutcome {
        client: Some(DaemonClient::new(
            connection.client().clone(),
            Some(connection),
            None,
        )),
        initialize_response: Some(initialize_response),
        verified_process,
        restart_only: initial.restart_only,
        verified_launch: initial.verified_launch,
        error: None,
        is_not_listening: false,
        cannot_start: None,
    }
}

/// A connect's outcome for `error`, in the wire's shape.
fn connect_refused(error: Value) -> ConnectOutcome {
    ConnectOutcome {
        client: None,
        initialize_response: None,
        verified_process: None,
        restart_only: false,
        verified_launch: false,
        error: Some(error),
        is_not_listening: false,
        cannot_start: None,
    }
}

/// A connect's outcome for the client's `error`: a token file still missing once the wait is over
/// means the service cannot start.
fn connect_failed(error: &ClientError) -> ConnectOutcome {
    let is_token_missing = matches!(
        error,
        ClientError::Token { source, .. } if source.kind() == io::ErrorKind::NotFound
    );
    ConnectOutcome {
        is_not_listening: error.is_not_listening(),
        cannot_start: is_token_missing.then(|| {
            serde_json::to_value(DaemonCannotStart::TokenFileMissing {})
                .expect("a reason the service cannot start writes as JSON")
        }),
        ..connect_refused(wire_error(error))
    }
}

/// How the system ended a process, as JavaScript reads it.
fn child_ended(end: ChildEnd) -> DaemonEnded {
    match end {
        ChildEnd::Stop => DaemonEnded::Stopped,
        ChildEnd::Kill => DaemonEnded::Killed,
    }
}

/// An ending's failure in the wire's shape: a failed call as the client reads it, any other
/// failure as an internal error with its causes in the message.
fn ending_error(error: &DaemonEndingError) -> Value {
    match error {
        DaemonEndingError::Client(error) => wire_error(error),
        DaemonEndingError::Identity(_)
        | DaemonEndingError::Pin(_)
        | DaemonEndingError::Wait(_)
        | DaemonEndingError::End(_)
        | DaemonEndingError::EndTask(_)
        | DaemonEndingError::RepairingNotEnded { .. }
        | DaemonEndingError::ManualStop(_)
        | DaemonEndingError::StaleStopRecord(_) => {
            wire_value(&JsonRpcError::internal(untyped_call::error_text(error)))
        }
    }
}

/// An ending's result as JavaScript reads it.
fn ending_outcome(
    ended: Result<DaemonEnded, Value>,
    manual_stop: Option<String>,
) -> DaemonEndingOutcome {
    match ended {
        Ok(end) => DaemonEndingOutcome {
            end: Some(end),
            manual_stop,
            error: None,
        },
        Err(error) => DaemonEndingOutcome {
            end: None,
            manual_stop: None,
            error: Some(error),
        },
    }
}

/// `duration` in whole milliseconds, as JavaScript reads a wait.
const fn millis(duration: Duration) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "every bound exported is seconds long, far below u32's range"
    )]
    let millis = duration.as_millis() as u32;
    millis
}

/// Hands each value of `subscription` to `on_event`, waiting for the page's callback each time,
/// until it ends or `cancel` fires, then sends the end.
async fn forward_stream(
    mut subscription: Subscription<RawReply>,
    on_event: ThreadsafeFunction<StreamEvent, (), StreamEvent, napi::Status, false>,
    cancel: CancellationToken,
) {
    let end_error = loop {
        let next = tokio::select! {
            () = cancel.cancelled() => break cancel_subscription(&subscription).await,
            next = subscription.next() => next,
        };
        let event = match next {
            None => break None,
            Some(Err(error)) => break Some(wire_error(&error)),
            Some(Ok(value)) => StreamEvent {
                value: Some(wire_reply(value)),
                is_end: false,
                error: None,
            },
        };
        // A page that no longer takes the stream's values is gone: the stream is canceled.
        if on_event.call_async(event).await.is_err() {
            break cancel_subscription(&subscription).await;
        }
    };
    let end = StreamEvent {
        value: None,
        is_end: true,
        error: end_error,
    };
    // An end the page no longer takes has no one left to tell.
    let _status = on_event.call(end, ThreadsafeFunctionCallMode::NonBlocking);
}

/// Cancels `subscription` on the daemon, answering the cancel's failure in the wire's shape.
async fn cancel_subscription(subscription: &Subscription<RawReply>) -> Option<Value> {
    subscription
        .cancel()
        .await
        .err()
        .map(|error| wire_error(&error))
}

/// A client failure as the wire-shaped JSON value the page reads.
fn wire_error(error: &ClientError) -> Value {
    wire_value(&untyped_call::wire_error(error))
}

/// A JSON-RPC error as the JSON value the page reads.
fn wire_value(error: &JsonRpcError) -> Value {
    serde_json::to_value(error).expect("a JSON-RPC error writes as JSON")
}

/// The request for `method`, checked against its contract, or its refusal as the page reads it.
fn checked_request(
    method: &str,
    params_json: String,
    attachments: Vec<Buffer>,
    is_subscription: bool,
) -> Result<RawRequest, Value> {
    let attachments = attachment_bytes(attachments);
    untyped_call::checked_request(method, params_json, attachments, is_subscription)
        .map_err(|refusal| wire_value(&refusal))
}

/// A reply's JSON text and attachments as the page reads them.
fn wire_reply(reply: RawReply) -> WireReply {
    WireReply {
        json: reply.json.get().to_owned(),
        attachments: buffers(reply.attachments),
    }
}

/// The page's attachments as the client sends them.
fn attachment_bytes(attachments: Vec<Buffer>) -> Vec<Bytes> {
    attachments
        .into_iter()
        .map(|attachment| Bytes::from(Vec::<u8>::from(attachment)))
        .collect()
}

/// The client's attachments as the page reads them.
fn buffers(attachments: Vec<Bytes>) -> Vec<Buffer> {
    attachments
        .into_iter()
        .map(|attachment| Buffer::from(attachment.to_vec()))
        .collect()
}
