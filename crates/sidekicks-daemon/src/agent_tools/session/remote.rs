//! Calls between the two session tool hosts. The source host enforces the
//! provider's live tool access. Its authenticated machine channel is the only
//! caller the receiving host accepts, and that host always resolves locally.

use std::sync::{Arc, OnceLock, Weak};

use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::page::{PAGE_MAX_BYTES, count_entries_fitting_one_frame};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::session::peer::{
    ReportedSession, SessionPeerAnswer, SessionPeerList, SessionPeerListRequest,
    SessionPeerListResponse, SessionPeerRead, SessionPeerReadRequest,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};

use super::{AgentToolError, SessionMessageService, SessionToolExecutor, ToolResult, list, read};
use crate::hosted_account::{HostedSignIn, RemoteGrant};
use crate::remote::lifecycle::RemoteControl;

mod directory;
pub(crate) use directory::Reports;

/// The provider host starts after method registration. Neither the registry nor
/// its handlers should hold that host open after shutdown.
pub(crate) struct Peers {
    account: Weak<HostedSignIn>,
    control: Weak<RemoteControl>,
    executor: OnceLock<Weak<SessionToolExecutor>>,
}

/// Register only these operations. No forwarded method receives tool names,
/// a path, a permission level, or a computer to forward to in turn.
pub(crate) fn register(
    builder: &mut MethodRegistryBuilder,
    messages: &SessionMessageService,
    account: &Arc<HostedSignIn>,
    control: &Arc<RemoteControl>,
) -> Result<(), RegistrationError> {
    let peers = Arc::new(Peers {
        account: Arc::downgrade(account),
        control: Arc::downgrade(control),
        executor: OnceLock::new(),
    });
    assert!(messages.peers.set(Arc::clone(&peers)).is_ok());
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

fn check_caller(context: &HandlerContext, grant: &RemoteGrant) -> Result<(), HandlerError> {
    if context.cancellation.is_cancelled() {
        return Err(HandlerError::Canceled);
    }
    let Some((PeerId::Machine { machine_id }, key)) = context.origin.remote_peer() else {
        return Err(denied());
    };
    if !authorized(grant, &machine_id, key) {
        return Err(denied());
    }
    Ok(())
}

fn authorized(grant: &RemoteGrant, id: &MachineId, key: [u8; 32]) -> bool {
    *id != grant.identity.machine_id
        && grant.active_machines().is_some_and(|list| {
            list.machines
                .iter()
                .any(|row| row.machine_id == *id && row.remote_control)
        })
        && grant
            .peers()
            .borrow()
            .get(&PeerId::Machine {
                machine_id: id.clone(),
            })
            .is_some_and(|peer| peer.channel_key() == key)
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
