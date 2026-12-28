//! A session's explicit choices override the immutable opening events in its history.
//! The same projection serves Review, reverse lookup and portable session capture.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use rusqlite::{Connection, Row};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::git::hosting::{
    ChangeRequestDetail, ChangeRequestIdentity, ChangeRequestState,
};
use sidekicks_contracts::git::links::{ChangeRequestLink, RequestCleanup, RequestWatch};
use sidekicks_contracts::git::local::GitSettledPayload;
use sidekicks_contracts::git::shared::{ChangeRequestNumber, HostHandle, HostingAddress};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::schema::SESSION_EVENTS_TABLE;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_binding, text_binding,
};
use sidekicks_store::database::stored_column::{StoredJsonFault, text_column};

use super::process::GitRunner;
use super::process::hosting::{GitHosting, HostingError};

pub mod watch;

/// Forward and reverse relationships, plus the active watch set.
pub const GIT_LINKS_STATEMENT_CAPACITY: usize = 3;

static BY_SESSION: LazyLock<String> =
    LazyLock::new(|| projection("session_id = ?1", "session_id = ?1"));
static BY_REQUEST: LazyLock<String> =
    LazyLock::new(|| projection("json_extract(payload, '$.requestNumber') = ?1", "url = ?2"));

/// The local choice and delivery cursor, including explicit removals. No credentials travel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PortableLink {
    /// The relationship presented in Review.
    pub link: ChangeRequestLink,
    /// False for an explicit removal that masks an older opening.
    pub linked: bool,
    /// The hosting account that granted permission to watch.
    pub viewer: Option<HostHandle>,
    /// The last observed and delivered changes.
    pub position: watch::Position,
    /// The exact head confirmed merged by the host.
    pub merged_head: Option<GitObjectId>,
    /// The one managed worktree selected at consent, never a branch-name reservation.
    pub cleanup_tree: Option<WorktreeId>,
}

/// Failure reading a relationship or validating transferred data.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    /// The read pool could not serve this read.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The stored relationship could not be read.
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
    /// Invalid or conflicting identity or state in the transferred session.
    #[error("The saved request link is inconsistent")]
    Invalid,
}

impl PortableLink {
    /// A link carries no automatic actions until the person explicitly enables them.
    pub fn new(request: ChangeRequestIdentity) -> Self {
        Self {
            link: ChangeRequestLink {
                request,
                watch: RequestWatch::Off,
                paused: false,
                cleanup: RequestCleanup::Ask,
                merged: false,
                cleanup_result: None,
            },
            linked: true,
            viewer: None,
            position: watch::Position::default(),
            merged_head: None,
            cleanup_tree: None,
        }
    }

    /// A settled request stops delivery. Only a confirmed merge can justify cleanup.
    pub fn settle(&mut self, detail: &ChangeRequestDetail) {
        if detail.state == ChangeRequestState::Open {
            return;
        }
        if detail.state == ChangeRequestState::Closed && self.link.cleanup == RequestCleanup::Remove
        {
            self.link.cleanup = RequestCleanup::Ask;
            self.cleanup_tree = None;
        }
        if detail.state == ChangeRequestState::Merged {
            self.link.merged = true;
            self.merged_head = Some(detail.head_commit_id.clone());
        }
        self.link.watch = RequestWatch::Off;
        self.link.paused = false;
        self.position = watch::Position::default();
    }

    /// Remove only this relationship. The historical opening remains available for navigation.
    pub fn unlink(&mut self) {
        self.linked = false;
        self.link.cleanup_result = None;
        self.link.watch = RequestWatch::Off;
        self.link.paused = false;
        self.link.cleanup = RequestCleanup::Ask;
        self.cleanup_tree = None;
        self.viewer = None;
        self.position = watch::Position::default();
    }
}

/// Resolve a raw hosted URL paired with a number. A redirected or mismatched number is refused.
pub fn identify(
    url: &HostingAddress,
    number: ChangeRequestNumber,
) -> Result<ChangeRequestIdentity, HostingError> {
    ChangeRequestIdentity::from_url(url)
        .filter(|request| request.number == number)
        .ok_or(HostingError::Refused)
}

/// A direct read can revisit an old opening. A write requires a current link or verified branch.
pub async fn selected_host<'a>(
    git: &'a GitRunner,
    (place, root): (Option<&'a Place>, &'a Path),
    reads: &DatabaseReadPool,
    session: SessionId,
    request: &ChangeRequestIdentity,
    write: bool,
) -> Result<GitHosting<'a>, HostingError> {
    let selected = request.clone();
    let stored = reads
        .read(ReadLength::Short, move |reader| {
            let mut statement = reader.prepare_cached(&BY_SESSION)?;
            let mut rows = statement.query([session.text().as_str()])?;
            let mut authorized = false;
            while let Some(row) = rows.next()? {
                if let Some(record) = projected(row)?
                    && record.link.request == selected
                {
                    if row.get::<_, bool>(2)? {
                        authorized = record.linked || (!write && authorized);
                    } else {
                        authorized = true;
                    }
                }
            }
            Ok::<_, HostingError>(authorized)
        })
        .await?;
    if stored {
        return GitHosting::for_request(git, place, root, reads, request).await;
    }
    let host = GitHosting::open(git, place, root, reads).await?;
    if host.identity(request.number)? != *request {
        return Err(HostingError::Refused);
    }
    host.require_request(request.number, &request.url).await?;
    Ok(host)
}

/// Read the complete state from the same snapshot as the session's other portable records.
pub fn portable(reader: &Connection, session: SessionId) -> Result<Vec<PortableLink>, LinkError> {
    let mut statement = reader.prepare_cached(&BY_SESSION)?;
    let mut rows = statement.query([session.text().as_str()])?;
    let mut links = BTreeMap::new();
    while let Some(row) = rows.next()? {
        if let Some(link) = projected(row)? {
            links.insert(link.link.request.url.0.as_str().to_owned(), link);
        }
    }
    Ok(links.into_values().collect())
}

/// Read the sessions for one canonical request, using the opening and relationship indexes.
pub fn sessions(
    reader: &Connection,
    request: &ChangeRequestIdentity,
) -> Result<Vec<SessionId>, LinkError> {
    let mut statement = reader.prepare_cached(&BY_REQUEST)?;
    let mut rows = statement.query(rusqlite::params![
        request.number.get(),
        request.url.0.as_str()
    ])?;
    let mut links = BTreeMap::new();
    while let Some(row) = rows.next()? {
        if let Some(link) = projected(row)?
            && &link.link.request == request
        {
            let session = text_column(row, 0, |text| SessionId::new(&text))?;
            links.insert(session, link.linked);
        }
    }
    Ok(links
        .into_iter()
        .filter_map(|(id, linked)| linked.then_some(id))
        .collect())
}

/// Read only explicit background demand. Plain links and opening events never start a reader.
pub fn demand(reader: &Connection) -> Result<Vec<(SessionId, PortableLink)>, LinkError> {
    let mut statement = reader.prepare_cached(
        "SELECT session_id, record FROM session_request_links WHERE demanded = 1",
    )?;
    let rows = statement.query_map([], |row| {
        let session = text_column(row, 0, |text| SessionId::new(&text))?;
        Ok((session, stored(row, 1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Insert the implicit starting state when a person first changes a link.
pub fn ensure(session: SessionId, initial: &PortableLink) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "INSERT INTO session_request_links(session_id,record) VALUES(@session,@record)
             ON CONFLICT (session_id,url) DO NOTHING",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@session", session.text().as_str()),
            json_list_binding("@record", initial),
        ]),
        expected_row_count: None,
    }
}

/// Commit a watch delivery or preference only if the previous state is still current.
pub fn replace(
    session: SessionId,
    original: &PortableLink,
    updated: &PortableLink,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE session_request_links SET record=@next
             WHERE session_id=@session AND url=@url AND record=@previous
               AND json_extract(@next, '$.link.request.url')=@url",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@session", session.text().as_str()),
            text_binding("@url", original.link.request.url.0.as_str()),
            json_list_binding("@previous", original),
            json_list_binding("@next", updated),
        ]),
        expected_row_count: Some(1),
    }
}

/// Replace any previous visit's state at activation. A copy cannot inherit delivery or cleanup
/// authority, and the receiving computer always decides about its own worktree.
pub fn restore(
    session: SessionId,
    links: Vec<PortableLink>,
    copy: bool,
) -> Result<Vec<WriteStatement>, LinkError> {
    let mut statements = vec![WriteStatement {
        sql: Cow::Borrowed("DELETE FROM session_request_links WHERE session_id=@session"),
        bindings: StatementBindings::Named(vec![text_binding("@session", session.text().as_str())]),
        expected_row_count: None,
    }];
    let mut seen = HashSet::new();
    for mut record in links {
        if record.link.request.repository().is_none()
            || !seen.insert(record.link.request.clone())
            || record.link.merged != record.merged_head.is_some()
            || record.position.grant.is_some()
                != (record.link.watch == RequestWatch::FollowUp && !record.link.paused)
            || (record.link.watch != RequestWatch::Off
                && (!record.linked || record.link.merged || record.viewer.is_none()))
        {
            return Err(LinkError::Invalid);
        }
        record.cleanup_tree = None;
        record.link.cleanup = RequestCleanup::Ask;
        record.link.cleanup_result = None;
        if copy || record.link.watch == RequestWatch::Off {
            record.link.watch = RequestWatch::Off;
            record.link.paused = false;
            record.position = watch::Position::default();
            record.viewer = None;
        }
        let mut insert = ensure(session, &record);
        insert.expected_row_count = Some(1);
        statements.push(insert);
    }
    Ok(statements)
}

// UNION ALL emits event rows first. The durable choice wins even if older history is copied in
// later. Both halves use the owning index and read in the same SQLite snapshot.
fn projection(events: &str, choices: &str) -> String {
    format!(
        "SELECT session_id, payload, 0 AS explicit FROM {SESSION_EVENTS_TABLE}
         WHERE type='{}' AND json_valid(payload)
           AND json_extract(payload, '$.cause')='pullRequestOpened' AND {events}
         UNION ALL
         SELECT session_id, record, 1 FROM session_request_links WHERE {choices}
         ORDER BY explicit",
        SessionEventType::GitSettled.as_str(),
    )
}

fn projected(row: &Row<'_>) -> rusqlite::Result<Option<PortableLink>> {
    if row.get::<_, bool>(2)? {
        return stored(row, 1).map(Some);
    }
    let GitSettledPayload::PullRequestOpened {
        host_kind,
        request_number,
        request_url,
        ..
    } = stored(row, 1)?
    else {
        return Ok(None);
    };
    Ok(ChangeRequestIdentity::from_url(&request_url)
        .filter(|request| request.host_kind == host_kind && request.number == request_number)
        .map(PortableLink::new))
}

fn stored<T: serde::de::DeserializeOwned>(row: &Row<'_>, index: usize) -> rusqlite::Result<T> {
    text_column(row, index, |text| {
        serde_json::from_str(&text).map_err(StoredJsonFault::from)
    })
}
