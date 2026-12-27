//! `session_search`'s handler: the search index's hits for the words, the sessions related to a
//! named one, or the sessions of a group or tag, narrowed by group, tag and project and grouped by
//! project, then session group, then session, each placed by its best session.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rusqlite::params;
use sidekicks_agent::tools::session::PageCursor;
use sidekicks_agent::tools::session::search::{
    GroupHits, HitPreview, NO_MATCHES, NO_PROJECT, ProjectHitEntry, ProjectHits, SessionHit,
    SessionSearchArguments, SessionSearchResults, cursor_unknown, relation_words,
};
use sidekicks_contracts::jsonrpc::page::fits_one_page;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{
    SessionSearchCursor, SessionSearchLimit, SessionSearchRequest, SessionSearchResponse,
};
use sidekicks_contracts::session::peer::PeerTarget;
use sidekicks_contracts::session::search::SESSION_SEARCH_PAGE_LIMIT_MAX;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackToolStanding};
use sidekicks_store::database::connection::read_pool::ReadLength;

use crate::agent_tools::AgentToolError;
use crate::agent_tools::session::list::{ListedSession, ListedSessions, read_listed_sessions};
use crate::orchestration::session_directory::{
    CallerReference, SessionDirectory, SessionDirectoryListing,
};

use super::{
    Selected, SessionToolExecutor, ToolResult,
    remote::discovery::{self, Choice},
};

// One session found, before it is grouped: its id, its best hit and why it is related.
struct Found {
    session_id: String,
    hit: Option<HitPreview>,
    reason: Option<String>,
}

/// `session_search` for a call `caller` makes, as its contract prints it, or [`NO_MATCHES`].
/// Refuses a `related_to` the directory does not resolve and a cursor that continues no held
/// search, in the text the model reads; fails as a read fails.
pub(crate) async fn search_sessions(
    executor: &SessionToolExecutor,
    call: &CallbackToolInvocation,
    arguments: SessionSearchArguments,
    mut row: Option<&mut sidekicks_contracts::session::tool::SessionToolUpdatedPayload>,
) -> ToolResult {
    let cursor = arguments.cursor.clone();
    let result = tokio::select! {
        biased;
        () = discovery::until_lost(call.standing.as_ref()) => Err(AgentToolError::Denied(CallbackToolStanding::REFUSAL.into())),
        result = combined(executor, call, arguments, row.as_deref_mut()) => result,
    };
    // Either the combined search or the selected owner can refuse its own cursor.
    if let (Some(row), Some(cursor), Err(AgentToolError::Refused(words))) = (row, cursor, &result)
        && (cursor_unknown(cursor.as_str()) == *words
            || cursor
                .as_str()
                .split_once(':')
                .is_some_and(|(_, inner)| cursor_unknown(inner) == *words))
    {
        row.failed = true;
        super::transcript::record_result(row, "Couldn't continue the search");
    }
    result
}

enum Source<'a> {
    Local(Option<SessionId>),
    Peer(&'a [Choice], Option<PeerTarget>),
}

async fn combined(
    executor: &SessionToolExecutor,
    call: &CallbackToolInvocation,
    mut arguments: SessionSearchArguments,
    mut row: Option<&mut sidekicks_contracts::session::tool::SessionToolUpdatedPayload>,
) -> ToolResult {
    let caller = call.session_id;
    let ListedSessions {
        sessions: listed,
        unread,
    } = read_listed_sessions(
        &executor.directory,
        &executor.line_reads,
        &executor.providers,
        Some(&caller),
    )
    .await?;
    let reports = executor.reports(call).await?;
    let mut sources = Vec::new();
    let mut warnings = Vec::new();
    if let Some(reference) = &arguments.related_to {
        let listing = SessionDirectoryListing {
            entries: listed.iter().map(|s| s.entry.clone()).collect(),
            unread,
        };
        let selected = listing.select(&reports, &caller, reference, CallerReference::AnySession)?;
        executor
            .address_row(
                call,
                row.as_deref_mut(),
                listing.labels(&reports).label(selected.title()),
            )
            .await?;
        match selected {
            Selected::Peer(choice) => {
                let rows = reports
                    .by_owner()
                    .find(|rows| rows[0].same_owner(choice))
                    .expect("the resolved choice belongs to these reports");
                sources.push(Source::Peer(rows, Some(choice.session.target)));
            }
            Selected::Local(entry) => sources.push(Source::Local(Some(entry.hosted_id()?))),
        }
    } else {
        sources.push(Source::Local(None));
        sources.extend(reports.by_owner().map(|rows| Source::Peer(rows, None)));
        warnings.clone_from(&reports.unread);
    }
    let cursor = arguments.cursor.take();
    let scope = scope_of(&arguments, caller, &sources)?;
    let first = if let Some(cursor) = &cursor {
        let invalid = || AgentToolError::Refused(cursor_unknown(cursor.as_str()));
        let (page, inner) = cursor.as_str().split_once(':').ok_or_else(invalid)?;
        let (prior, index) = page.split_once('.').ok_or_else(invalid)?;
        let index = index.parse::<usize>().map_err(|_position| invalid())?;
        if prior != scope || index >= sources.len() || (index == 0 && inner.is_empty()) {
            return Err(invalid());
        }
        if !inner.is_empty() {
            arguments.cursor =
                Some(PageCursor::new(inner.to_owned()).map_err(|_cursor| invalid())?);
        }
        index
    } else {
        0
    };
    let mut hits = Vec::new();
    let mut next_cursor = None;
    for (index, source) in sources.iter().enumerate().skip(first) {
        let remaining = SESSION_SEARCH_PAGE_LIMIT_MAX - hits.len();
        if remaining == 0 {
            next_cursor = Some(format!("{scope}.{index}:"));
            break;
        }
        let limit =
            SessionSearchLimit::new(i64::try_from(remaining).expect("a session page fits i64"))
                .expect("space remains on this page");
        let next = match source {
            Source::Local(related) => {
                let (local, next) =
                    local_page(executor, &listed, *related, &arguments, limit).await?;
                hits.extend(local.into_iter().map(|(s, hit)| (s.group.clone(), hit)));
                next
            }
            Source::Peer(rows, related) => {
                match discovery::peer_page(rows, *related, arguments.clone(), limit).await? {
                    Some((peer, next)) => {
                        hits.extend(peer);
                        next
                    }
                    None => {
                        warnings.push(format!(
                            "Could not search sessions on {}.",
                            rows[0].session.line.computer
                        ));
                        None
                    }
                }
            }
        };
        if let Some(next) = next {
            next_cursor = Some(format!("{scope}.{index}:{}", next.as_str()));
            break;
        }
        arguments.cursor = None;
    }
    if sources
        .iter()
        .any(|source| matches!(source, Source::Peer(rows, _) if !rows[0].current()))
    {
        return Err(discovery::unavailable());
    }
    render(hits, next_cursor, warnings, row)
}

// The index keeps each machine's snapshot. Bind its cursor to this search and the ordered
// set of authenticated computers, so an unavailable or replaced computer cannot shift a page.
fn scope_of(
    arguments: &SessionSearchArguments,
    caller: SessionId,
    sources: &[Source<'_>],
) -> ToolResult<String> {
    let owners = sources
        .iter()
        .map(|source| match source {
            Source::Local(target) => (caller, *target, None),
            Source::Peer(rows, target) => (rows[0].scope(caller), None, *target),
        })
        .collect::<Vec<_>>();
    let bytes = serde_json::to_vec(&(caller, arguments, owners)).map_err(AgentToolError::failed)?;
    Ok(blake3::hash(&bytes).to_string())
}

/// A ranked match retains the owner's record until it can be replaced by its checked line.
pub(super) type Page<T> = (Vec<(T, SessionHit)>, Option<SessionSearchCursor>);

pub(super) async fn local_page<'a>(
    executor: &SessionToolExecutor,
    listed: &'a [ListedSession],
    related: Option<SessionId>,
    arguments: &SessionSearchArguments,
    limit: SessionSearchLimit,
) -> ToolResult<Page<&'a ListedSession>> {
    let related = match related {
        None => None,
        Some(target) => {
            let relevance = arguments.relevance.unwrap_or_default();
            let list = executor
                .related
                .read(target)
                .await
                .map_err(AgentToolError::failed)?;
            Some(
                list.related
                    .into_iter()
                    .filter(|entry| relevance.admits(entry.kind))
                    .map(|entry| {
                        let reason = relation_words(
                            entry.kind,
                            entry.session_is_source,
                            entry.message_count.map(SafeInt::get),
                        );
                        (entry.session_id.to_string(), reason)
                    })
                    .collect::<Vec<_>>(),
            )
        }
    };
    let (found, next_cursor) = if let Some(query) = &arguments.query {
        let after_cursor = arguments
            .cursor
            .as_ref()
            .map(|cursor| {
                SessionSearchCursor::new(cursor.as_str().to_owned())
                    .ok_or_else(|| AgentToolError::Refused(cursor_unknown(cursor.as_str())))
            })
            .transpose()?;
        let request = SessionSearchRequest {
            query: query.clone(),
            after_cursor,
            limit: Some(limit),
        };
        let response = executor
            .index
            .search_sessions(
                request,
                Arc::clone(&executor.directory.read_damaged_from_sequence),
            )
            .await
            .map_err(|error| match HandlerError::from(error) {
                // The index refuses only a cursor that continues no search it holds.
                HandlerError::Refused(_) => {
                    let cursor = arguments
                        .cursor
                        .as_ref()
                        .map_or("", |cursor| cursor.as_str());
                    AgentToolError::Refused(cursor_unknown(cursor))
                }
                other @ (HandlerError::Internal(_) | HandlerError::Canceled) => {
                    AgentToolError::failed(other)
                }
            })?;
        let reasons: Option<HashMap<String, String>> =
            related.map(|related| related.into_iter().collect());
        let (groups, next_cursor) = match response {
            SessionSearchResponse::Continuing(page) => {
                (page.groups.into_vec(), Some(page.next_cursor))
            }
            SessionSearchResponse::Terminal(page) => (page.groups, None),
        };
        let found: Vec<Found> = groups
            .into_iter()
            .filter_map(|group| {
                let session_id = group.session_id.to_string();
                let reason = match &reasons {
                    None => None,
                    Some(reasons) => Some(reasons.get(&session_id)?.clone()),
                };
                let best = group.hits.as_slice().first().map(|hit| HitPreview {
                    id: hit.cursor.clone(),
                    preview: hit.line.clone(),
                });
                Some(Found {
                    session_id,
                    hit: best,
                    reason,
                })
            })
            .collect();
        (found, next_cursor)
    } else {
        let found = match related {
            Some(related) => related
                .into_iter()
                .map(|(session_id, reason)| Found {
                    session_id,
                    hit: None,
                    reason: Some(reason),
                })
                .collect(),
            None => listed
                .iter()
                .map(|session| Found {
                    session_id: session.entry.id.clone(),
                    hit: None,
                    reason: None,
                })
                .collect(),
        };
        (found, None)
    };
    let tagged = match &arguments.tag {
        None => None,
        Some(tag) => {
            Some(read_tagged_sessions(&executor.directory, &fold_name(tag.as_str())).await?)
        }
    };
    let group = arguments
        .group
        .as_ref()
        .map(|group| fold_name(group.as_str()));
    let project = arguments
        .project
        .as_ref()
        .map(|project| fold_name(project.as_str()));
    let is_named = |name: Option<&str>, wanted: Option<&str>| {
        wanted.is_none_or(|wanted| name.is_some_and(|name| fold_name(name) == wanted))
    };
    let by_id: HashMap<&str, &ListedSession> = listed
        .iter()
        .map(|session| (session.entry.id.as_str(), session))
        .collect();
    let mut matches = found.into_iter().filter_map(|found| {
        let session = *by_id.get(found.session_id.as_str())?;
        let is_kept = is_named(session.group.as_deref(), group.as_deref())
            && is_named(session.entry.project.as_deref(), project.as_deref())
            && tagged
                .as_ref()
                .is_none_or(|tagged| tagged.contains(&found.session_id));
        is_kept.then_some((session, found))
    });
    let size = usize::try_from(limit.get()).expect("a page limit is positive");
    // Tag, group and relation searches have no index snapshot. Continue after the
    // last matching identity in the same directory or relation order.
    let position_of =
        |session: &ListedSession| blake3::hash(session.entry.id.as_bytes()).to_string();
    if arguments.query.is_none()
        && let Some(cursor) = &arguments.cursor
        && !matches.any(|(session, _)| position_of(session) == cursor.as_str())
    {
        return Err(AgentToolError::Refused(cursor_unknown(cursor.as_str())));
    }
    let mut hits = matches
        .take(size + 1)
        .map(|(session, found)| {
            (
                session,
                SessionHit {
                    line: session.line.clone(),
                    hit: found.hit,
                    reason: found.reason,
                },
            )
        })
        .collect::<Vec<_>>();
    if arguments.query.is_some() {
        return Ok((hits, next_cursor));
    }
    let next = if hits.len() > size {
        hits.truncate(size);
        Some(
            SessionSearchCursor::new(position_of(hits[size - 1].0))
                .ok_or_else(|| AgentToolError::Refused("Cannot continue this search.".into()))?,
        )
    } else {
        None
    };
    Ok((hits, next))
}

fn render(
    hits: Vec<(Option<String>, SessionHit)>,
    next_cursor: Option<String>,
    warnings: Vec<String>,
    row: Option<&mut sidekicks_contracts::session::tool::SessionToolUpdatedPayload>,
) -> ToolResult {
    if hits.is_empty() && next_cursor.is_none() && warnings.is_empty() {
        if let Some(row) = row {
            row.result = Some("0 sessions".into());
        }
        return Ok(NO_MATCHES.to_owned());
    }
    let results = SessionSearchResults {
        projects: grouped(hits),
        next_cursor,
    };
    let sections = warnings
        .into_iter()
        .map(|words| (words, None))
        .chain(results.sections().into_iter().map(|(words, hit)| {
            let entry = hit.map(|session| {
                let detail = session
                    .hit
                    .as_ref()
                    .map(|hit| hit.preview.as_str())
                    .or(session.reason.as_deref());
                (&session.line, detail)
            });
            (words, entry)
        }))
        .collect();
    let words = super::list::show_sessions(row, sections);
    fits_one_page(&words, &()).map_err(|_budget| {
        AgentToolError::Refused("Too many matches for one reply. Narrow the search.".into())
    })?;
    Ok(words)
}

// A tag and its descendants. In the index's binary order '0' immediately follows '/',
// so this range covers the literal slash prefix even when the tag contains % or _.
async fn read_tagged_sessions(
    directory: &SessionDirectory,
    tag_folded: &str,
) -> Result<HashSet<String>, AgentToolError> {
    let tag_folded = tag_folded.to_owned();
    directory
        .pool
        .read(ReadLength::Short, move |reader| {
            reader
                .prepare_cached(
                    "SELECT session_id FROM session_tags
                       WHERE tag_folded = ?1
                          OR (tag_folded >= ?1 || '/' AND tag_folded < ?1 || '0')",
                )?
                .query_map(params![tag_folded], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<HashSet<_>>>()
                .map_err(AgentToolError::from)
        })
        .await
}

// The hits, best first, under their projects and session groups, each project and group placed
// where its best session is.
fn grouped(hits: Vec<(Option<String>, SessionHit)>) -> Vec<ProjectHits> {
    let mut projects: Vec<ProjectHits> = Vec::new();
    for (group_name, hit) in hits {
        let project_name = hit
            .line
            .project
            .clone()
            .unwrap_or_else(|| NO_PROJECT.to_owned());
        let place = projects
            .iter()
            .position(|project| project.name == project_name)
            .unwrap_or_else(|| {
                projects.push(ProjectHits {
                    name: project_name,
                    entries: Vec::new(),
                });
                projects.len() - 1
            });
        let project = &mut projects[place];
        let Some(group_name) = &group_name else {
            project
                .entries
                .push(ProjectHitEntry::Session(Box::new(hit)));
            continue;
        };
        let group = project.entries.iter_mut().find_map(|entry| match entry {
            ProjectHitEntry::Group(group) if group.name == *group_name => Some(group),
            ProjectHitEntry::Group(_) | ProjectHitEntry::Session(_) => None,
        });
        match group {
            Some(group) => group.sessions.push(hit),
            None => project.entries.push(ProjectHitEntry::Group(GroupHits {
                name: group_name.clone(),
                sessions: vec![hit],
            })),
        }
    }
    projects
}
