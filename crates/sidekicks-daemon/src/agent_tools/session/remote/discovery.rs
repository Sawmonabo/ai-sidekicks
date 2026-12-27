//! Discovery answers from the receiving machine's own catalog and index.
//! Only the originating tool may combine computers or resolve a name.

use std::sync::Arc;

use futures::{StreamExt as _, stream};
use sidekicks_agent::tools::session::{SessionReference, search::SessionHit};
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::message::MAX_CALLS_IN_FLIGHT;
use sidekicks_contracts::jsonrpc::page::PAGE_MAX_BYTES;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::session::methods::SessionSearchLimit;
use sidekicks_contracts::session::peer::discovery::{
    PeerHit, SessionPeerOptionsResponse, SessionPeerSearchRequest, SessionPeerSearchResponse,
    SessionSearchArguments,
};
use sidekicks_contracts::session::peer::{PeerTarget, SessionPeerOptions, SessionPeerSearch};
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackToolStanding};

pub(in crate::agent_tools::session) use super::directory::{Choice, unavailable, until_lost};
use super::directory::{Computers, Owner};
use super::{AgentToolError, Peers, SessionToolExecutor, ToolResult, check_caller, denied, list};
use crate::agent_tools::session::{options, search};
use crate::orchestration::session_directory::SessionDirectoryListing;

pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    peers: &Arc<Peers>,
) -> Result<(), RegistrationError> {
    let catalog = Arc::clone(peers);
    builder.register::<SessionPeerOptions, _>(move |_, context| {
        let peers = Arc::clone(&catalog);
        Box::pin(async move {
            let (executor, grant) = peers.admit(&context).await?;
            let result = options::local_options(&executor, None).await;
            check_caller(&context, &grant)?;
            result.map_err(|error| HandlerError::Internal(Box::new(error)))
        })
    })?;
    let search = Arc::clone(peers);
    builder.register::<SessionPeerSearch, _>(move |request, context| {
        let peers = Arc::clone(&search);
        Box::pin(async move {
            let (executor, grant) = peers.admit(&context).await?;
            let result = local_search(&executor, request).await;
            check_caller(&context, &grant)?;
            match result {
                Ok(page) => Ok(page),
                Err(AgentToolError::Refused(words)) => {
                    Ok(SessionPeerSearchResponse::Refused { words })
                }
                Err(AgentToolError::Denied(_)) => Err(denied()),
                Err(AgentToolError::Failed(error)) => Err(HandlerError::Internal(error)),
            }
        })
    })
}

// Do not require a computer to have any existing sessions before offering its projects.
pub(in crate::agent_tools::session) async fn all_options(
    executor: &SessionToolExecutor,
    call: &CallbackToolInvocation,
    local: SessionPeerOptionsResponse,
) -> ToolResult<(String, u64)> {
    let mut words = local.words;
    let mut count = local.count.get();
    let Some(Computers {
        grant,
        control,
        targets,
    }) = executor.computers(call).await
    else {
        return Ok((words, count));
    };
    let mut queries = stream::iter(targets)
        .map(|computer| {
            let grant = grant.clone();
            let control = Arc::clone(&control);
            async move {
                let result = if let Some(owner) = Owner::open(&control, grant, &computer).await {
                    owner
                        .query::<SessionPeerOptions>(&EmptyPayload {})
                        .await
                        .ok()
                        .map(|page| (owner, page))
                } else {
                    None
                };
                (computer.name, result)
            }
        })
        .buffered(MAX_CALLS_IN_FLIGHT);
    let mut owners = Vec::new();
    let mut bytes = json_utf8_byte_length(&words).map_err(AgentToolError::failed)?;
    let lost = until_lost(call.standing.as_ref());
    tokio::pin!(lost);
    loop {
        let next = tokio::select! {
            biased;
            () = &mut lost => return Err(AgentToolError::Denied(CallbackToolStanding::REFUSAL.into())),
            next = queries.next() => next,
        };
        let Some((name, result)) = next else {
            break;
        };
        let addition = match result {
            Some((owner, page)) => {
                owners.push(owner);
                count = count
                    .checked_add(page.count.get() + 1)
                    .ok_or_else(unavailable)?;
                format!("\n\ncomputer {name}\n{}", page.words)
            }
            None => format!("\n\nCould not list options on {name}."),
        };
        // Both strings already include the JSON quotes. Keep a single pair.
        bytes += json_utf8_byte_length(&addition).map_err(AgentToolError::failed)? - 2;
        if bytes > PAGE_MAX_BYTES {
            return Err(AgentToolError::Refused(
                "The available options exceed one reply.".into(),
            ));
        }
        words.push_str(&addition);
    }
    if owners.iter().any(|owner| !owner.current()) {
        return Err(unavailable());
    }
    Ok((words, count))
}

async fn local_search(
    executor: &SessionToolExecutor,
    request: SessionPeerSearchRequest,
) -> ToolResult<SessionPeerSearchResponse> {
    let listed = list::read_listed_sessions(
        &executor.directory,
        &executor.line_reads,
        &executor.providers,
        None,
    )
    .await?;
    let related = match (request.related, request.arguments.related_to.as_ref()) {
        (None, None) => None,
        (Some(target), Some(reference))
            if reference.as_str() == target.session_id.text().as_str() =>
        {
            let listing = SessionDirectoryListing {
                entries: listed.sessions.iter().map(|s| s.entry.clone()).collect(),
                unread: listed.unread,
            };
            let entry = listing.selected(target).ok_or_else(unavailable)?;
            Some(entry.hosted_id()?)
        }
        _ => return Err(unavailable()),
    };
    let (hits, next_cursor) = search::local_page(
        executor,
        &listed.sessions,
        related,
        &request.arguments,
        request.limit,
    )
    .await?;
    let hits = hits
        .into_iter()
        .filter_map(|(session, hit)| {
            Some(PeerHit {
                target: session.entry.peer_target()?,
                hit: hit.hit,
                reason: hit.reason,
            })
        })
        .collect();
    let hits = BoundedVec::new(hits).ok_or_else(unavailable)?;
    Ok(SessionPeerSearchResponse::Page { hits, next_cursor })
}

// An id or name from the peer's reply cannot stand in for any other machine's session.
pub(in crate::agent_tools::session) async fn peer_page(
    rows: &[Choice],
    related: Option<PeerTarget>,
    mut arguments: SessionSearchArguments,
    limit: SessionSearchLimit,
) -> ToolResult<Option<search::Page<Option<String>>>> {
    let owner = rows.first().ok_or_else(unavailable)?.owner();
    if let Some(target) = related {
        arguments.related_to = Some(
            SessionReference::new(target.session_id.to_string()).map_err(AgentToolError::failed)?,
        );
    }
    let request = SessionPeerSearchRequest {
        arguments,
        related,
        limit,
    };
    let response = owner.query::<SessionPeerSearch>(&request).await;
    let (hits, next_cursor) = match response {
        Ok(SessionPeerSearchResponse::Page { hits, next_cursor }) => (hits.into_vec(), next_cursor),
        Ok(SessionPeerSearchResponse::Refused { words }) => {
            return Err(AgentToolError::Refused(words));
        }
        Err(_) if related.is_none() && request.arguments.cursor.is_none() => return Ok(None),
        Err(error) => return Err(error),
    };
    if hits.len() > usize::try_from(limit.get()).expect("nonnegative page limit")
        || next_cursor.as_ref().is_some_and(|next| {
            request
                .arguments
                .cursor
                .as_ref()
                .is_some_and(|cursor| next.as_str() == cursor.as_str())
        })
    {
        return Err(unavailable());
    }
    let mut matches = Vec::with_capacity(hits.len());
    for hit in hits {
        let index = rows
            .binary_search_by_key(&hit.target.session_id, |choice| {
                choice.session.target.session_id
            })
            .map_err(|_insertion_point| unavailable())?;
        let row = &rows[index].session;
        if row.target != hit.target {
            return Err(unavailable());
        }
        matches.push((
            row.group.clone(),
            SessionHit {
                line: row.line.clone(),
                hit: hit.hit,
                reason: hit.reason,
            },
        ));
    }
    Ok(Some((matches, next_cursor)))
}
