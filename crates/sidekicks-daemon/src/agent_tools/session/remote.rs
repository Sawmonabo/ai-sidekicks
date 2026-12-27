//! Calls between the two session tool hosts. The source host enforces the
//! provider's live tool access. Its authenticated machine channel is the only
//! caller the receiving host accepts, and that host always resolves locally.

use std::sync::{Arc, OnceLock, Weak};

use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::page::{PAGE_MAX_BYTES, count_entries_fitting_one_frame};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::peer::{
    ReportedSession, SessionPeerAnswer, SessionPeerList, SessionPeerListRequest,
    SessionPeerListResponse, SessionPeerRead, SessionPeerReadRequest, SessionPeerReceipt,
    SessionPeerSend,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};

use super::{AgentToolError, SessionMessageService, SessionToolExecutor, ToolResult, list, read};
use crate::hosted_account::{HostedSignIn, RemoteGrant};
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
    /// Only the latest ids and names, never provider text or transport handles.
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
    let directory = Arc::clone(&peers);
    builder.register::<SessionPeerList, _>(move |request, context| {
        let peers = Arc::clone(&directory);
        Box::pin(async move {
            let (executor, grant) = peers.admit(&context).await?;
            let page = executor.local_sessions(request).await?;
            check_caller(&context, &grant)?;
            Ok(page)
        })
    })?;
    let staging = Arc::clone(&peers);
    builder.register::<sidekicks_contracts::session::peer::SessionPeerFileWrite, _>(
        move |request, context| {
            let peers = Arc::clone(&staging);
            Box::pin(async move {
                let (executor, grant) = peers.admit(&context).await?;
                let endpoint = caller_endpoint(&context, &grant)?;
                let result = executor
                    .actions
                    .messages
                    .receive_peer_file(&grant, &endpoint, request, &context.cancellation)
                    .await;
                check_caller(&context, &grant)?;
                result.map_err(|e| HandlerError::Internal(Box::new(e)))
            })
        },
    )?;
    let sending = Arc::clone(&peers);
    builder.register::<SessionPeerSend, _>(move |request, context| {
        let peers = Arc::clone(&sending);
        Box::pin(async move {
            let (executor, grant) = peers.admit(&context).await?;
            let endpoint = caller_endpoint(&context, &grant)?;
            let result = executor
                .actions
                .messages
                .receive_peer(&grant, endpoint, request, &context.cancellation)
                .await;
            check_caller(&context, &grant)?;
            result.map_err(|e| HandlerError::Internal(Box::new(e)))
        })
    })?;
    let receipts = Arc::clone(&peers);
    builder.register::<SessionPeerReceipt, _>(move |request, context| {
        let peers = Arc::clone(&receipts);
        Box::pin(async move {
            let (executor, grant) = peers.admit(&context).await?;
            let endpoint = caller_endpoint(&context, &grant)?;
            while_authorized(&context, &grant, &endpoint, async {
                let mut changes = peers.changes.subscribe();
                loop {
                    let result = executor
                        .actions
                        .messages
                        .lookup_peer(&endpoint, request.route, None)
                        .await
                        .map_err(|e| HandlerError::Internal(Box::new(e)))?;
                    if !matches!(&result,
                        sidekicks_contracts::session::peer::send::PeerReceipt::Recorded {
                            state, finished: false, ..
                        } if Some(*state) == request.after
                    ) {
                        return Ok(result);
                    }
                    changes
                        .changed()
                        .await
                        .map_err(|_| HandlerError::Canceled)?;
                }
            })
            .await
        })
    })?;
    builder.register::<SessionPeerRead, _>(move |request, context| {
        let peers = Arc::clone(&peers);
        Box::pin(async move {
            let (executor, grant) = peers.admit(&context).await?;
            let result = executor.read_local(request).await;
            check_caller(&context, &grant)?;
            answer(result)
        })
    })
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

    async fn admit(
        &self,
        context: &HandlerContext,
    ) -> Result<(Arc<SessionToolExecutor>, RemoteGrant), HandlerError> {
        let grant = self
            .account
            .upgrade()
            .ok_or_else(denied)?
            .remote_grant()
            .await
            .ok_or_else(denied)?;
        check_caller(context, &grant)?;
        let executor = self
            .executor
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(denied)?;
        Ok((executor, grant))
    }
}

fn denied() -> HandlerError {
    DomainError::new(
        "No access to this computer",
        RefusalCode::MachinePermissionDenied,
    )
    .into()
}

fn caller_endpoint(
    context: &HandlerContext,
    grant: &RemoteGrant,
) -> Result<Endpoint, HandlerError> {
    if context.cancellation.is_cancelled() {
        return Err(HandlerError::Canceled);
    }
    let Some((PeerId::Machine { machine_id }, key)) = context.origin.remote_peer() else {
        return Err(denied());
    };
    Endpoint::verified(grant, &machine_id, key).ok_or_else(denied)
}

fn check_caller(context: &HandlerContext, grant: &RemoteGrant) -> Result<(), HandlerError> {
    caller_endpoint(context, grant).map(drop)
}

// A peer can lose permission while a provider or the session log is still pending.
async fn while_authorized<T>(
    context: &HandlerContext,
    grant: &RemoteGrant,
    caller: &Endpoint,
    read: impl Future<Output = Result<T, HandlerError>>,
) -> Result<T, HandlerError> {
    let result = tokio::select! {
        biased;
        () = context.cancellation.cancelled() => return Err(HandlerError::Canceled),
        () = grant.stop.cancelled() => return Err(denied()),
        () = grant.until_disabled(&caller.machine) => return Err(denied()),
        result = read => result,
    };
    check_caller(context, grant)?;
    result
}

fn answer(result: ToolResult) -> Result<SessionPeerAnswer, HandlerError> {
    match result {
        Ok(words) => Ok(SessionPeerAnswer::Answer { words }),
        Err(AgentToolError::Refused(words)) => Ok(SessionPeerAnswer::Refused { words }),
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
                named: listed.entry.name.is_some(),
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

    async fn read_local(&self, request: SessionPeerReadRequest) -> ToolResult {
        let unavailable = || {
            AgentToolError::Refused("This conversation is unavailable. List sessions again.".into())
        };
        if request.arguments.session.as_str() != request.target.session_id.text().as_str() {
            return Err(unavailable());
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
