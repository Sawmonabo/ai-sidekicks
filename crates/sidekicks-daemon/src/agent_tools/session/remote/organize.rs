//! Resolve names on the caller. The owner accepts only exact targets, never
//! resolves a second computer and never manufactures a local calling session.

use std::sync::Arc;

use sidekicks_agent::tools::session::SessionReference;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::peer::organize::{SessionGroupArguments, SessionUpdateArguments};
use sidekicks_contracts::session::peer::{
    PeerTarget, SessionPeerAnswer, SessionPeerGroup, SessionPeerUpdate,
};
use sidekicks_contracts::session::tool::SessionToolUpdatedPayload;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_provider::driver::callback_tool::{
    CallbackToolInvocation, CallbackToolStanding, CallbackWrite,
};
use sidekicks_store::events::log_service::admission::AppendCancellation;

use super::directory::{Reports, unavailable};
use super::{AgentToolError, PeerCall, Peers, SessionToolExecutor, ToolResult, answer};
use crate::agent_tools::session::{
    CallerReference, Selected, SessionDirectoryEntry, SessionDirectoryListing, acting_level,
};
use crate::orchestration::session_directory::reported::scoped_id;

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

/// Register owner-only mutations. Duplicate registration fails startup.
pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    peers: &Arc<Peers>,
) -> Result<(), RegistrationError> {
    peers.method::<SessionPeerUpdate>(builder, |call, request| {
        Box::pin(call.organize(Operation::Update(request)))
    })?;
    peers.method::<SessionPeerGroup>(builder, |call, request| {
        Box::pin(call.organize(Operation::Group(request)))
    })
}

impl PeerCall {
    async fn organize(
        &self,
        request: Operation<PeerTarget>,
    ) -> Result<SessionPeerAnswer, HandlerError> {
        let authority = self.authority();
        let listing = self.listing().await?;
        let selected = request.resolve(|target| listing.selected(target).ok_or_else(unavailable));
        answer(match selected {
            Ok(selected) => self.executor.apply_organization(&authority, selected).await,
            Err(error) => Err(error),
        })
    }

    pub(super) fn authority(&self) -> Authority<'static> {
        Authority::Peer {
            guard: self.guard(),
            machine: self.grant.identity.machine_id.clone(),
            key: self.endpoint.local_key,
        }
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
        let other = |reference: &SessionReference| {
            !CallerReference::ThisNamesCaller.names_caller(reference.as_str())
        };
        match self {
            Self::Update(update) => std::iter::once(&update.session)
                .chain(&update.link)
                .chain(&update.unlink)
                .any(other),
            Self::Group(group) => group
                .project_session
                .iter()
                .chain(group.add.iter().flatten())
                .chain(group.remove.iter().flatten())
                .any(other),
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
        row: Option<&mut SessionToolUpdatedPayload>,
    ) -> ToolResult {
        self.organize(call, listing, Operation::Update(request), row)
            .await
    }

    /// Resolve the project selector and all members before creating or moving a group.
    pub(in crate::agent_tools) async fn group(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        request: SessionGroupArguments,
        row: Option<&mut SessionToolUpdatedPayload>,
    ) -> ToolResult {
        self.organize(call, listing, Operation::Group(request), row)
            .await
    }

    async fn organize(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        request: Operation<SessionReference>,
        row: Option<&mut SessionToolUpdatedPayload>,
    ) -> ToolResult {
        let reports = if request.needs_reports() {
            self.reports(call).await?
        } else {
            Reports::default()
        };
        let mut owner = None;
        let mixed = request.mixed();
        let labels = listing.labels(&reports);
        let mut names = Vec::new();
        let selected = request.resolve(|reference| {
            let selected = listing.select(
                &reports,
                &call.session_id,
                &reference,
                CallerReference::ThisNamesCaller,
            )?;
            if let Selected::Peer(choice) = selected {
                owner.get_or_insert(choice);
            }
            names.push(labels.label(selected.title()));
            Ok(selected)
        })?;
        if !names.is_empty() {
            self.address_row(call, row, &names.join(", @")).await?;
        }
        if let Some(peer) = owner {
            let request = selected.resolve(|item| match item {
                Selected::Peer(row) if peer.same_owner(row) => Ok(row.session.target),
                Selected::Local(_) | Selected::Peer(_) => {
                    Err(AgentToolError::Refused(mixed.into()))
                }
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
            Selected::Peer(_) => Err(unavailable()),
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
