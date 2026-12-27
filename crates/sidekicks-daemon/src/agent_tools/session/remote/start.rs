//! A copy stays with its native conversation. For a fresh start, a computer
//! with no existing sessions can still supply a project and its provider.

use std::error::Error;
use std::sync::{Arc, Weak};

use sidekicks_agent::tools::session::start::{
    LevelOrigin, SessionStartArguments, SessionStartResult,
};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::project::ProjectName;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::directory::SessionWorkingFolderUpdateRequest;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::peer::send::PeerRoute;
use sidekicks_contracts::session::peer::start::{
    PeerOpening, SessionPeerStartRequest, SessionPeerStartResponse,
};
use sidekicks_contracts::session::peer::{PeerTarget, SessionPeerStart};
use sidekicks_contracts::session::tool::SessionToolUpdatedPayload;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_ipc::registry::{MethodRegistryBuilder, RegistrationError};
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackToolStanding};
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::machine::local::read_local_machine;

use super::directory::{Computers, Owner, unavailable, until_lost};
use super::send::{PeerPrompt, alias};
use super::{
    AgentToolError, Authority, Endpoint, Peers, SessionToolExecutor, ToolResult, peer_result,
};
use crate::agent_tools::session::{
    SessionDirectoryListing, acting_level, send::send_error, start::Creation, tool_error,
};
use crate::orchestration::session_directory::reported::scoped_id;
use crate::orchestration::session_messages::peers::digest;
use crate::orchestration::session_messages::send::{
    FirstCheckout, SessionSendError, checkout_changed,
};

/// Register a single owner-only creation. Serialize through naming and checkout
/// as well as the creation service's own idempotent write.
pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    peers: &Arc<Peers>,
) -> Result<(), RegistrationError> {
    let starts = Arc::new(KeyedLock::new());
    peers.method::<SessionPeerStart>(builder, move |call, request| {
        let starts = Arc::clone(&starts);
        Box::pin(async move {
            let authority = call.authority();
            let key = creation_key(&call.endpoint, request.source, request.message_id);
            let _hold = starts.acquire(key.clone()).await;
            let mut created = None;
            let result = call
                .executor
                .start_here(&authority, key, request, &mut created)
                .await;
            let result = match result {
                Err(AgentToolError::Failed(error)) if created.is_some() => {
                    tracing::warn!(
                        error = &RedactedError::new(error.as_ref()) as &(dyn Error + 'static),
                        "could not finish preparing the peer session"
                    );
                    Err(AgentToolError::Refused(
                        "Could not prepare the first message.".into(),
                    ))
                }
                result => result,
            };
            let name = match (&result, created) {
                (Err(AgentToolError::Refused(_)), Some(session)) => {
                    call.check()?;
                    call.executor.created_title(session, &authority).await
                }
                _ => None,
            };
            peer_result(result, |words| SessionPeerStartResponse::Refused {
                created,
                name,
                words,
            })
        })
    })
}

// Scope the original provider operation to both the registered computer
// and its calling session. Never treat an unscoped message id as a create key.
fn creation_key(endpoint: &Endpoint, source: SessionId, id: QueueItemId) -> ClientUuid {
    let caller = scoped_id(&endpoint.machine, endpoint.key, source);
    let mut hash = blake3::Hasher::new();
    hash.update(b"sidekicks.peer.session.start\0");
    hash.update(uuid::Uuid::from(caller).as_bytes());
    hash.update(uuid::Uuid::from(id).as_bytes());
    let mut bytes = [0; 16];
    hash.finalize_xof().fill(&mut bytes);
    let scoped = uuid::Builder::from_custom_bytes(bytes).into_uuid();
    ClientUuid::new(scoped.to_string()).expect("a scoped operation is a UUID")
}

impl SessionToolExecutor {
    /// Resolve the approved operation before resolving names. An old receipt
    /// must not follow a rename, a signed-in account change or a different host.
    pub(in crate::agent_tools::session) async fn start_elsewhere(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        request: &SessionStartArguments,
        id: QueueItemId,
        hash: &str,
        mut row: Option<&mut SessionToolUpdatedPayload>,
    ) -> ToolResult<Option<String>> {
        if request.computer.is_none() && request.from_session.is_none() {
            return Ok(None);
        }
        let level = acting_level(call)?;
        let messages = &self.actions.messages;
        let Some((owner, from)) = self.start_owner(call, listing, request).await? else {
            return Ok(None);
        };
        let files = self
            .message_files(call, request.files.clone().unwrap_or_default())
            .await?;
        let mut settings = self.start_settings(call, listing, request).await?;
        if from.is_none()
            && settings.project.is_none()
            && let Some(project) = self.project(Some(call), None).await?
        {
            // A terminal folder name alone is not a project. Only a verified
            // local project can supply a default on another computer.
            settings.project = Some(
                self.pool
                    .read(ReadLength::Short, move |reader| {
                        let name = reader.query_row(
                            "SELECT name FROM projects WHERE id=?1",
                            [project.to_string()],
                            |row| row.get::<_, String>(0),
                        )?;
                        ProjectName::new(name).map_err(AgentToolError::failed)
                    })
                    .await?,
            );
        }
        let create = SessionPeerStartRequest {
            source: call.session_id,
            message_id: id,
            level,
            from,
            settings,
        };
        let local = alias(call, listing)?.unwrap_or(call.session_id);
        if !owner.current() {
            return Err(unavailable());
        }
        acting_level(call)?;
        messages
            .reserve_peer_start(local, id, hash)
            .await
            .map_err(send_error)?;
        let response = tokio::select! {
            biased;
            () = until_lost(call.standing.as_ref()) => {
                return Err(AgentToolError::Denied(CallbackToolStanding::REFUSAL.into()));
            }
            answer = owner.query::<SessionPeerStart>(&create) => match answer {
                Ok(response) => response,
                Err(AgentToolError::Refused(_)) => {
                    return Err(AgentToolError::Refused(format!(
                        "Could not confirm the start on {}. Check session_list before starting \
                         another session. The first message was not queued.", owner.endpoint.name
                    )));
                }
                Err(error) => return Err(error),
            },
        };
        let mut address = |id: &str, name: &str| {
            let label = listing.labels(&super::Reports::default()).label((id, name));
            if let Some(row) = row.as_deref_mut() {
                super::super::transcript::address(row, label.clone());
            }
            label
        };
        let (created, prepared) = match response {
            SessionPeerStartResponse::Refused {
                words,
                created: None,
                ..
            } => {
                return Err(AgentToolError::Refused(words));
            }
            SessionPeerStartResponse::Refused {
                words,
                created: Some(session),
                name,
            } => {
                let scoped = scoped_id(&owner.endpoint.machine, owner.endpoint.key, session);
                if let Some(name) = name {
                    address(&scoped.to_string(), &name);
                }
                (
                    format!("Session {scoped} created"),
                    Err(AgentToolError::Refused(words)),
                )
            }
            SessionPeerStartResponse::Created {
                target,
                name,
                label,
                provider,
                model,
                project,
                copied_from,
                opening,
            } => {
                let started = SessionStartResult {
                    id: scoped_id(
                        &owner.endpoint.machine,
                        owner.endpoint.key,
                        target.session_id,
                    )
                    .to_string(),
                    name,
                    provider,
                    model,
                    project,
                    branch: opening.branch.clone(),
                    level: opening.level,
                    level_origin: copied_from.map_or(LevelOrigin::Yours, |name| {
                        LevelOrigin::CopiedSession { name }
                    }),
                };
                let label = address(&started.id, &label);
                (started.to_string(), Ok((target, label, *opening)))
            }
        };
        let wait = request.wait.unwrap_or_default();
        let answer = async {
            // This proof belongs to the original invocation even when authority
            // to post the first message disappears between the two effects.
            messages
                .writer
                .write(vec![sidekicks_session::messaging::peers::created(
                    id, local, hash, &created,
                )])
                .await
                .map_err(AgentToolError::failed)?;
            let (target, name, opening) = prepared?;
            if opening.level > level {
                return Err(AgentToolError::Refused(
                    "The permission level changed. First message not sent.".into(),
                ));
            }
            // Keep the exact registration even when the computer goes offline
            // between answering the create and admitting the first message.
            let endpoint = owner
                .endpoint
                .refreshed(&owner.grant)
                .ok_or_else(unavailable)?;
            self.send_to_peer(
                call,
                listing,
                PeerPrompt {
                    endpoint,
                    grant: owner.grant.clone(),
                    route: PeerRoute {
                        message_id: id,
                        source: call.session_id,
                        target,
                    },
                    name,
                    digest: hash.into(),
                    body: request.message.clone(),
                    files,
                    wait,
                    opening: Some(opening),
                },
            )
            .await
        }
        .await;
        match answer {
            Ok(answer) if wait => Ok(Some(answer)),
            Ok(answer) => Ok(Some(format!("{created}\n{answer}"))),
            Err(error) => Err(super::super::start::prompt_error(
                Some(&created),
                error,
                row,
            )),
        }
    }

    async fn start_owner(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        request: &SessionStartArguments,
    ) -> ToolResult<Option<(Arc<Owner>, Option<PeerTarget>)>> {
        let wanted = if let Some(name) = &request.computer {
            self.named_computer(call, name.as_str()).await?
        } else {
            None
        };
        if let Some(reference) = &request.from_session {
            let reports = self.reports(call).await?;
            let selected = reports.resolve(listing, reference)?;
            let mismatch = || {
                AgentToolError::Refused(
                    "Start a copy on the computer that owns the original session.".into(),
                )
            };
            let Some(choice) = selected else {
                if wanted.is_some() {
                    return Err(mismatch());
                }
                return Ok(None);
            };
            let owner = choice.owner();
            if request.computer.is_some()
                && wanted
                    .as_ref()
                    .is_none_or(|(_, endpoint)| endpoint.pin != owner.endpoint.pin)
            {
                return Err(mismatch());
            }
            if !owner.current() {
                return Err(unavailable());
            }
            return Ok(Some((Arc::clone(owner), Some(choice.session.target))));
        }
        let Some((computers, endpoint)) = wanted else {
            return Ok(None);
        };
        let owner = tokio::select! {
            biased;
            () = until_lost(call.standing.as_ref()) => {
                return Err(AgentToolError::Denied(CallbackToolStanding::REFUSAL.into()));
            }
            owner = Owner::open(&computers.control, computers.grant, &endpoint) => {
                owner.ok_or_else(unavailable)?
            }
        };
        Ok(Some((owner, None)))
    }

    async fn named_computer(
        &self,
        call: &CallbackToolInvocation,
        name: &str,
    ) -> ToolResult<Option<(Computers, Endpoint)>> {
        let local = read_local_machine(&self.pool)
            .await
            .map_err(AgentToolError::failed)?
            .ok_or_else(unavailable)?;
        let wanted = fold_name(name);
        let here = fold_name(&local.name) == wanted;
        if let Some(mut computers) = self.computers(call).await {
            computers
                .targets
                .retain(|entry| fold_name(&entry.name) == wanted);
            if computers.targets.len() + usize::from(here) > 1 {
                return Err(AgentToolError::Refused(format!(
                    "More than one computer is named \"{name}\"."
                )));
            }
            if let Some(endpoint) = computers.targets.pop() {
                return Ok(Some((computers, endpoint)));
            }
        }
        if here {
            return Ok(None);
        }
        Err(AgentToolError::Refused(format!(
            "No computer named \"{name}\"."
        )))
    }

    async fn start_here(
        &self,
        authority: &Authority<'_>,
        key: ClientUuid,
        request: SessionPeerStartRequest,
        confirmed: &mut Option<SessionId>,
    ) -> ToolResult<SessionPeerStartResponse> {
        authority.check()?;
        if let Some(original) = self
            .actions
            .forks
            .creation
            .read_creation(key.clone())
            .await
            .map_err(tool_error)?
        {
            *confirmed = Some(original.session_id);
            return Err(AgentToolError::Refused(
                "This start was already requested. Check session_list for the original session."
                    .into(),
            ));
        }
        let source = if let Some(target) = request.from {
            let listing = self
                .directory
                .read_entries()
                .await
                .map_err(AgentToolError::failed)?;
            Some(listing.selected(target).ok_or_else(unavailable)?.clone())
        } else {
            None
        };
        let creation = Creation {
            key,
            source: source.as_ref(),
            level: request.level,
            settings: request.settings,
        };
        let (started, target) = self
            .create_start(authority, creation, None, confirmed)
            .await?;
        let result = started.result;
        let opening = PeerOpening {
            level: result.level,
            branch: result.branch,
            checkout: started
                .checkout
                .as_ref()
                .map(|selected| digest(&selected.request))
                .transpose()
                .map_err(send_error)?,
            fork_tree: started.checkout.and_then(|selected| selected.fork_tree),
        };
        Ok(SessionPeerStartResponse::Created {
            target: target.peer_target().ok_or_else(unavailable)?,
            name: result.name,
            label: started.label,
            provider: result.provider,
            model: result.model,
            project: result.project,
            copied_from: match result.level_origin {
                LevelOrigin::Yours => None,
                LevelOrigin::CopiedSession { name } => Some(name),
            },
            opening: Box::new(opening),
        })
    }
}

impl Peers {
    /// Match the original creation key before accepting files or a first prompt.
    pub(crate) async fn created_for(
        &self,
        endpoint: &Endpoint,
        route: PeerRoute,
    ) -> Result<bool, SessionSendError> {
        let executor = self
            .executor
            .get()
            .and_then(Weak::upgrade)
            .ok_or(SessionSendError::Denied)?;
        let key = creation_key(endpoint, route.source, route.message_id);
        Ok(executor
            .actions
            .forks
            .creation
            .read_creation(key)
            .await
            .map_err(|error| SessionSendError::Internal(Box::new(error)))?
            .is_some_and(|record| record.session_id == route.target.session_id))
    }

    /// Rebuild the owner's original selection without trusting a path from a
    /// peer. Check after staging and again under the actual delivery hold.
    pub(crate) async fn check_opening(
        &self,
        session: SessionId,
        opening: &PeerOpening,
    ) -> Result<(), SessionSendError> {
        let executor = self
            .executor
            .get()
            .and_then(Weak::upgrade)
            .ok_or(SessionSendError::Denied)?;
        if executor.actions.messages.level(session).await? > opening.level {
            return Err(SessionSendError::Refused(
                "The new session's permission level changed. First message not sent.".into(),
            ));
        }
        let selected = executor
            .selected_checkout(session, None, opening.fork_tree)
            .await
            .map_err(|error| match error {
                AgentToolError::Denied(_) => SessionSendError::Denied,
                AgentToolError::Refused(words) => SessionSendError::Refused(words),
                AgentToolError::Failed(error) => SessionSendError::Internal(error),
            })?;
        let Some((_, folder, _)) = selected else {
            return if opening.checkout.is_none()
                && opening.fork_tree.is_none()
                && opening.branch.is_none()
            {
                Ok(())
            } else {
                Err(checkout_changed())
            };
        };
        let request = SessionWorkingFolderUpdateRequest {
            session_id: session,
            path: FilesystemPath::new(folder.to_string_lossy().into_owned())
                .map_err(|error| SessionSendError::Internal(Box::new(error)))?,
        };
        if opening.checkout.as_ref() != Some(&digest(&request)?) {
            return Err(checkout_changed());
        }
        FirstCheckout {
            folders: Arc::clone(&executor.actions.folders),
            request,
            branch: opening.branch.clone(),
            fork_tree: opening.fork_tree,
        }
        .check()
        .await
    }
}
