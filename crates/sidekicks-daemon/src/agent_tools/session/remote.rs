//! Calls between the two session tool hosts. The source host enforces the
//! provider's live tool access. Its authenticated machine channel is the only
//! caller the receiving host accepts, and that host always resolves locally.

use std::sync::{Arc, OnceLock, Weak};

use futures::future::BoxFuture;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::page::{PAGE_MAX_BYTES, count_entries_fitting_one_frame};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method::Method;
use sidekicks_contracts::session::peer::send::PeerReceipt;
use sidekicks_contracts::session::peer::{
    ReportedSession, SessionPeerAnswer, SessionPeerFileWrite, SessionPeerList,
    SessionPeerListRequest, SessionPeerListResponse, SessionPeerRead, SessionPeerReadRequest,
    SessionPeerReceipt, SessionPeerReply, SessionPeerSend,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_store::events::log_service::admission::AppendCancellation;
use tokio_util::sync::CancellationToken;

use super::transcript::SessionReply;
use super::{AgentToolError, SessionMessageService, SessionToolExecutor, ToolResult, list, read};
use crate::hosted_account::{HostedSignIn, RemoteGrant};
use crate::orchestration::session_directory::SessionDirectoryListing;
use crate::orchestration::session_messages::peers::Endpoint;
use crate::remote::lifecycle::RemoteControl;

mod ask;
mod directory;
pub(super) mod discovery;
mod organize;
mod send;
mod start;
mod stop;
mod wait;
pub(crate) use directory::Reports;
pub(in crate::agent_tools::session) use organize::Authority;

/// The provider host starts after method registration. Neither the registry nor
/// its handlers should hold that host open after shutdown.
pub(crate) struct Peers {
    /// Files in flight for an authenticated message.
    pub(crate) files: crate::orchestration::session_messages::peers::files::Incoming,
    account: Weak<HostedSignIn>,
    pub(crate) control: Weak<RemoteControl>,
    /// Only the latest addresses and displayed titles, never last replies or transport handles.
    known: std::sync::Mutex<directory::Known>,
    /// Contact or a newly admitted outbound message can release the next delivery.
    pub(crate) outbox: tokio::sync::watch::Sender<()>,
    /// An external terminal has no hosted event. Keep admitted envelopes across link drops.
    pub(crate) terminal: std::sync::Mutex<
        std::collections::HashMap<
            sidekicks_contracts::run::queue::QueueItemId,
            sidekicks_contracts::session::peer::send::PeerMessage,
        >,
    >,
    executor: OnceLock<Weak<SessionToolExecutor>>,
    /// Local receipt updates wake only the peer delivery followers.
    pub(crate) changes: tokio::sync::watch::Sender<()>,
}

/// Register only these operations. No forwarded method receives tool names,
/// a path, local authority, or a computer to forward to in turn.
pub(crate) fn register(
    builder: &mut MethodRegistryBuilder,
    messages: &SessionMessageService,
    account: &Arc<HostedSignIn>,
    control: &Arc<RemoteControl>,
) -> Result<(), RegistrationError> {
    let peers = Arc::new(Peers {
        files: Default::default(),
        account: Arc::downgrade(account),
        known: Default::default(),
        outbox: tokio::sync::watch::Sender::new(()),
        terminal: Default::default(),
        control: Arc::downgrade(control),
        executor: OnceLock::new(),
        changes: tokio::sync::watch::Sender::new(()),
    });
    assert!(messages.peers.set(Arc::clone(&peers)).is_ok());
    ask::register(builder, &peers)?;
    discovery::register(builder, &peers)?;
    organize::register(builder, &peers)?;
    start::register(builder, &peers)?;
    stop::register(builder, &peers)?;
    wait::register(builder, &peers)?;
    peers.method::<SessionPeerList>(builder, |call, request| {
        Box::pin(call.executor.local_sessions(request))
    })?;
    peers.method::<SessionPeerFileWrite>(builder, |call, request| {
        Box::pin(async move {
            call.executor
                .actions
                .messages
                .receive_peer_file(&call.grant, &call.endpoint, request, call.guard())
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))
        })
    })?;
    peers.method::<SessionPeerSend>(builder, |call, request| {
        Box::pin(async move {
            call.executor
                .actions
                .messages
                .receive_peer(&call.endpoint, request, call.guard())
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))
        })
    })?;
    let changed = peers.changes.clone();
    peers.method::<SessionPeerReceipt>(builder, move |call, request| {
        let mut changes = changed.subscribe();
        Box::pin(call.while_authorized(async move {
            loop {
                let result = call
                    .executor
                    .actions
                    .messages
                    .lookup_peer(&call.endpoint, request.route, None)
                    .await
                    .map_err(|error| HandlerError::Internal(Box::new(error)))?;
                if !matches!(
                    &result,
                    PeerReceipt::Recorded { state, finished: false, .. }
                        if Some(*state) == request.after
                ) {
                    return Ok(result);
                }
                changes
                    .changed()
                    .await
                    .map_err(|_| HandlerError::Canceled)?;
            }
        }))
    })?;
    peers.method::<SessionPeerRead>(builder, |call, request| {
        Box::pin(async move {
            match call.executor.read_local(request).await {
                Ok(page) => reply(Ok(page)),
                Err(read::ReadError::Tool(error)) => reply(Err(error)),
                Err(read::ReadError::Position(words)) => {
                    Ok(SessionPeerReply::PositionRefused { words })
                }
            }
        })
    })
}

fn reply(result: ToolResult<SessionReply>) -> Result<SessionPeerReply, HandlerError> {
    peer_result(
        result.map(|SessionReply { words, display }| SessionPeerReply::Answer { words, display }),
        |words| SessionPeerReply::Refused { words },
    )
}

impl Peers {
    /// No remembered destination survives a disabled grant.
    pub(crate) fn forget_destinations(&self) {
        sidekicks_std::mutex_lock::lock(&self.known).clear();
    }
    /// Only the signed-in grant can release an already queued delivery.
    pub(crate) async fn grant(&self) -> Option<RemoteGrant> {
        self.account.upgrade()?.remote_grant().await
    }
    /// Bind the same reader, cursors and operation services the local tools use.
    pub(crate) fn bind(&self, executor: &Arc<SessionToolExecutor>) {
        assert!(self.executor.set(Arc::downgrade(executor)).is_ok());
    }

    // Every entry point resolves the authenticated channel exactly once. The
    // same grant and both original keys must still be valid on return.
    fn method<M: Method + 'static>(
        self: &Arc<Self>,
        builder: &mut MethodRegistryBuilder,
        run: impl for<'a> Fn(&'a PeerCall, M::Params) -> BoxFuture<'a, Result<M::Result, HandlerError>>
        + Send
        + Sync
        + 'static,
    ) -> Result<(), RegistrationError>
    where
        M::Params: Send + 'static,
        M::Result: Send + 'static,
    {
        let peers = Arc::clone(self);
        let run = Arc::new(run);
        builder.register::<M, _>(move |request, context| {
            let peers = Arc::clone(&peers);
            let run = Arc::clone(&run);
            Box::pin(async move {
                let Some((PeerId::Machine { machine_id }, key)) = context.origin.remote_peer()
                else {
                    return Err(denied());
                };
                let grant = peers.grant().await.ok_or_else(denied)?;
                if context.cancellation.is_cancelled() {
                    return Err(HandlerError::Canceled);
                }
                let endpoint = Endpoint::verified(&grant, &machine_id, key).ok_or_else(denied)?;
                let executor = peers
                    .executor
                    .get()
                    .and_then(Weak::upgrade)
                    .ok_or_else(denied)?;
                let call = PeerCall {
                    executor,
                    grant,
                    endpoint,
                    cancellation: context.cancellation,
                };
                let result = run(&call, request).await;
                call.check()?;
                result
            })
        })
    }
}

struct PeerCall {
    executor: Arc<SessionToolExecutor>,
    grant: RemoteGrant,
    endpoint: Endpoint,
    cancellation: CancellationToken,
}

impl PeerCall {
    fn check(&self) -> Result<(), HandlerError> {
        if self.cancellation.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        self.endpoint
            .current(&self.grant)
            .then_some(())
            .ok_or_else(denied)
    }

    // Keep the same live check under the receiving writer's append lock.
    fn guard(&self) -> AppendCancellation {
        let endpoint = self.endpoint.clone();
        let grant = self.grant.clone();
        AppendCancellation::while_current(self.cancellation.clone(), move || {
            endpoint.current(&grant)
        })
    }

    async fn listing(&self) -> Result<SessionDirectoryListing, HandlerError> {
        let listing = self
            .executor
            .directory
            .read_entries()
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        self.check()?;
        Ok(listing)
    }

    // Only reads and disposable copies can be abandoned this way. An
    // already admitted write must settle even when its channel closes.
    async fn while_authorized<T>(
        &self,
        read: impl Future<Output = Result<T, HandlerError>>,
    ) -> Result<T, HandlerError> {
        tokio::select! {
            biased;
            () = self.cancellation.cancelled() => Err(HandlerError::Canceled),
            () = self.grant.stop.cancelled() => Err(denied()),
            () = self.grant.until_disabled(&self.endpoint.machine) => Err(denied()),
            result = read => result,
        }
    }
}

fn denied() -> HandlerError {
    DomainError::new(
        "No access to this computer",
        RefusalCode::MachinePermissionDenied,
    )
    .into()
}

fn answer(result: ToolResult) -> Result<SessionPeerAnswer, HandlerError> {
    peer_result(
        result.map(|words| SessionPeerAnswer::Answer { words }),
        |words| SessionPeerAnswer::Refused { words },
    )
}

// A tool refusal is an answer. Never expose a loss of authority or an internal
// failure as text from the tool.
fn peer_result<T>(
    result: ToolResult<T>,
    refused: impl FnOnce(String) -> T,
) -> Result<T, HandlerError> {
    match result {
        Ok(value) => Ok(value),
        Err(AgentToolError::Refused(words)) => Ok(refused(words)),
        Err(AgentToolError::Denied(_)) => Err(denied()),
        Err(AgentToolError::Failed(error)) => Err(HandlerError::Internal(error)),
    }
}

impl SessionToolExecutor {
    async fn local_sessions(
        &self,
        request: SessionPeerListRequest,
    ) -> Result<SessionPeerListResponse, HandlerError> {
        let listed =
            list::read_listed_sessions(&self.directory, &self.line_reads, &self.providers, None)
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        let mut incomplete = !listed.unread.is_empty();
        let mut sessions = Vec::new();
        for listed in listed.sessions {
            let Some(target) = listed.entry.peer_target() else {
                incomplete = true;
                continue;
            };
            if request.after.is_some_and(|last| target.session_id <= last) {
                continue;
            }
            sessions.push(ReportedSession {
                target,
                route_name: listed.entry.name,
                archived: listed.entry.is_archived,
                group: listed.group,
                line: listed.line,
            });
        }
        sessions.sort_unstable_by_key(|row| row.target.session_id);
        let count = count_entries_fitting_one_frame(
            &sessions,
            sessions.len(),
            PAGE_MAX_BYTES,
            json_utf8_byte_length,
        )
        .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        let more = count < sessions.len();
        sessions.truncate(count);
        Ok(SessionPeerListResponse {
            sessions,
            more,
            incomplete,
        })
    }

    async fn read_local(
        &self,
        request: SessionPeerReadRequest,
    ) -> Result<SessionReply, read::ReadError> {
        let unavailable = || {
            AgentToolError::Refused("This conversation is unavailable. List sessions again.".into())
        };
        if request.arguments.session.as_str() != request.target.session_id.text().as_str() {
            return Err(unavailable().into());
        }
        let key = self.cursor_key.as_ref().ok_or_else(unavailable)?;
        let listing = self
            .directory
            .read_entries()
            .await
            .map_err(AgentToolError::failed)?;
        let target = listing.selected(request.target).ok_or_else(unavailable)?;
        read::read_selected(
            &self.directory,
            &self.sessions,
            key,
            target,
            request.arguments,
        )
        .await
    }
}
