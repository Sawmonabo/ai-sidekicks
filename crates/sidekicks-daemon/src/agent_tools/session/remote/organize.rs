//! Resolve names on the caller. The owner accepts only exact targets, never
//! resolves a second computer and never manufactures a local calling session.

use std::sync::Arc;

use sidekicks_agent::tools::session::SessionReference;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::peer::organize::{SessionGroupArguments, SessionUpdateArguments};
use sidekicks_contracts::session::peer::{
    PeerTarget, SessionPeerAnswer, SessionPeerGroup, SessionPeerUpdate,
};
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::driver::callback_tool::{
    CallbackToolInvocation, CallbackToolStanding, CallbackWrite,
};
use sidekicks_store::events::log_service::admission::AppendCancellation;

use super::directory::{Choice, Reports, unavailable};
use super::{
    AgentToolError, Peers, RemoteGrant, SessionToolExecutor, ToolResult, answer, caller_endpoint,
    check_caller, denied,
};
use crate::agent_tools::session::{
    CallerReference, SessionDirectoryEntry, SessionDirectoryListing, acting_level,
};
use crate::orchestration::session_directory::{THIS_SESSION, reported::scoped_id};

/// Authority at each write. A peer has the authenticated machine's grant only.
pub(in crate::agent_tools::session) enum Authority<'a> {
    /// The calling tool, including a verified terminal caller.
    Tool(&'a CallbackToolInvocation),
    /// The original channel and this computer's identity at selection.
    Peer {
        /// Reject cancellation or changes to either machine's grant.
        guard: AppendCancellation,
        /// Computer hosting the selected sessions.
        machine: MachineId,
        /// Its registered key, used to scope directory ids.
        key: [u8; 32],
    },
}

enum Operation<T> {
    Update(SessionUpdateArguments<T>),
    Group(SessionGroupArguments<T>),
}

enum Selected<'a> {
    Local(&'a SessionDirectoryEntry),
    Other(&'a Choice),
}

/// Register owner-only mutations. Duplicate registration fails startup.
pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    peers: &Arc<Peers>,
) -> Result<(), RegistrationError> {
    let updates = Arc::clone(peers);
    builder.register::<SessionPeerUpdate, _>(move |request, context| {
        let peers = Arc::clone(&updates);
        Box::pin(async move { peers.organize(context, Operation::Update(request)).await })
    })?;
    let groups = Arc::clone(peers);
    builder.register::<SessionPeerGroup, _>(move |request, context| {
        let peers = Arc::clone(&groups);
        Box::pin(async move { peers.organize(context, Operation::Group(request)).await })
    })
}

impl Peers {
    async fn organize(
        &self,
        context: HandlerContext,
        request: Operation<PeerTarget>,
    ) -> Result<SessionPeerAnswer, HandlerError> {
        let (executor, grant) = self.admit(&context).await?;
        let authority = Authority::peer(&context, &grant)?;
        let listing = executor
            .directory
            .read_entries()
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        check_caller(&context, &grant)?;
        let selected = request.resolve(|target| listing.selected(target).ok_or_else(unavailable));
        let result = match selected {
            Ok(selected) => executor.apply_organization(&authority, selected).await,
            Err(error) => Err(error),
        };
        check_caller(&context, &grant)?;
        answer(result)
    }
}

impl<T> Operation<T> {
    fn resolve<U>(self, resolve: impl FnMut(T) -> ToolResult<U>) -> ToolResult<Operation<U>> {
        Ok(match self {
            Self::Update(update) => Operation::Update(update.resolve(resolve)?),
            Self::Group(group) => Operation::Group(group.resolve(resolve)?),
        })
    }
}

impl Operation<SessionReference> {
    // The caller's own metadata never needs a network lookup.
    fn needs_reports(&self) -> bool {
        match self {
            Self::Update(update) => std::iter::once(&update.session)
                .chain(&update.link)
                .chain(&update.unlink)
                .any(|r| r.as_str() != THIS_SESSION),
            Self::Group(group) => group
                .project_session
                .iter()
                .chain(group.add.iter().flatten())
                .chain(group.remove.iter().flatten())
                .any(|r| r.as_str() != THIS_SESSION),
        }
    }

    fn mixed(&self) -> &'static str {
        match self {
            Self::Update(_) => "Link sessions on the same computer.",
            Self::Group(_) => "Choose sessions in one project on the same computer.",
        }
    }
}

impl SessionToolExecutor {
    /// Resolve both ends of each link before an update can change anything.
    pub(in crate::agent_tools) async fn update(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        request: SessionUpdateArguments,
    ) -> ToolResult {
        self.organize(call, listing, Operation::Update(request))
            .await
    }

    /// Resolve the project selector and all members before creating or moving a group.
    pub(in crate::agent_tools) async fn group(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        request: SessionGroupArguments,
    ) -> ToolResult {
        self.organize(call, listing, Operation::Group(request))
            .await
    }

    async fn organize(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        request: Operation<SessionReference>,
    ) -> ToolResult {
        let reports = if request.needs_reports() {
            self.reports(call).await?
        } else {
            Reports::default()
        };
        let mut owner = None;
        let mixed = request.mixed();
        let selected = request.resolve(|reference| {
            if reference.as_str() != THIS_SESSION
                && let Some(choice) = reports.resolve(listing, &reference)?
            {
                owner.get_or_insert(choice);
                return Ok(Selected::Other(choice));
            }
            listing
                .resolve(call, &reference, CallerReference::ThisNamesCaller)
                .map(Selected::Local)
        })?;
        if let Some(peer) = owner {
            let request = selected.resolve(|item| match item {
                Selected::Other(row) if peer.same_owner(row) => Ok(row.session.target),
                _ => Err(AgentToolError::Refused(mixed.into())),
            })?;
            acting_level(call)?;
            let standing = call.standing.as_ref();
            return match request {
                Operation::Update(update) => {
                    peer.answer::<SessionPeerUpdate>(&update, standing).await
                }
                Operation::Group(group) => peer.answer::<SessionPeerGroup>(&group, standing).await,
            };
        }
        let request = selected.resolve(|item| match item {
            Selected::Local(entry) => Ok(entry),
            Selected::Other(_) => Err(unavailable()),
        })?;
        self.apply_organization(&Authority::Tool(call), request)
            .await
    }

    async fn apply_organization(
        &self,
        authority: &Authority<'_>,
        request: Operation<&SessionDirectoryEntry>,
    ) -> ToolResult {
        authority.check()?;
        match request {
            Operation::Update(update) => self.update_selected(authority, update).await,
            Operation::Group(group) => self.group_selected(authority, group).await,
        }
    }
}

impl Authority<'_> {
    /// Capture the authenticated caller and both channel keys before a lookup.
    pub(in crate::agent_tools::session) fn peer(
        context: &HandlerContext,
        grant: &RemoteGrant,
    ) -> Result<Self, HandlerError> {
        let endpoint = caller_endpoint(context, grant)?;
        let machine = grant.identity.machine_id.clone();
        let key = grant
            .peers()
            .borrow()
            .get(&PeerId::Machine {
                machine_id: machine.clone(),
            })
            .ok_or_else(denied)?
            .channel_key();
        let grant = grant.clone();
        let guard = AppendCancellation::while_current(context.cancellation.clone(), move || {
            endpoint.current(&grant)
        });
        Ok(Self::Peer {
            guard,
            machine,
            key,
        })
    }

    /// A result on another computer uses the same scoped id as its directory line.
    pub(in crate::agent_tools::session) fn display_id(&self, id: SessionId) -> SessionId {
        match self {
            Self::Tool(_) => id,
            Self::Peer { machine, key, .. } => scoped_id(machine, *key, id),
        }
    }

    /// Refuse the next action on caller loss or revocation.
    pub(in crate::agent_tools::session) fn check(&self) -> ToolResult<()> {
        match self {
            Self::Tool(call) => acting_level(call).map(drop),
            Self::Peer { guard, .. } if guard.is_canceled() => {
                Err(AgentToolError::Denied(CallbackToolStanding::REFUSAL.into()))
            }
            Self::Peer { .. } => Ok(()),
        }
    }

    /// Retain the same live check at the session append boundary.
    pub(in crate::agent_tools::session) async fn submit<F: Future>(
        &self,
        submit: impl FnOnce(Option<AppendCancellation>) -> F,
    ) -> ToolResult<F::Output> {
        self.check()?;
        Ok(match self {
            Self::Tool(call) => {
                CallbackWrite::Action
                    .submit(call.standing.as_ref(), submit)
                    .await
            }
            Self::Peer { guard, .. } => submit(Some(guard.clone())).await,
        })
    }

    /// Once admitted, let the workspace finish or clean up one action on disconnect.
    pub(in crate::agent_tools::session) async fn settle_action<T, F>(
        &self,
        submit: impl FnOnce(AppendCancellation) -> F + Send + 'static,
    ) -> ToolResult<T>
    where
        T: Send + 'static,
        F: Future<Output = ToolResult<T>> + Send + 'static,
    {
        match self {
            Self::Tool(call) => crate::agent_tools::settle_action(call, submit).await,
            Self::Peer { guard, .. } => {
                self.check()?;
                let guard = guard.clone();
                crate::agent_tools::settle(None, move |abandoned| {
                    submit(guard.requiring(move || !abandoned.is_cancelled()))
                })
                .await
            }
        }
    }
}
