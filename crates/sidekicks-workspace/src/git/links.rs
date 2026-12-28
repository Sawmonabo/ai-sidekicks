//! A session's explicit choices override the immutable opening events in its history.
//! The same projection serves Review, reverse lookup and portable session capture.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use rusqlite::{Connection, Row};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::git::hosting::{
    ChangeRequestDetail, ChangeRequestIdentity, ChangeRequestState,
};
use sidekicks_contracts::git::links::{
    ChangeRequestLink, ChangeRequestSessions, RequestCleanup, RequestCleanupResult, RequestWatch,
};
use sidekicks_contracts::git::local::GitSettledPayload;
use sidekicks_contracts::git::shared::{ChangeRequestNumber, HostHandle, HostingAddress};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::schema::SESSION_EVENTS_TABLE;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_binding, text_binding,
};
use sidekicks_store::database::stored_column::{StoredJsonFault, text_column};
use sidekicks_store::events::session::ownership::writable_sql;
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, session_read_bound};
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;

use super::process::GitRunner;
use super::process::hosting::{GitHosting, HostingError};

pub mod watch;

/// Forward and reverse relationships, historical receipts, active demand and grant lookup.
pub const GIT_LINKS_STATEMENT_CAPACITY: usize = 6;

static ACTIVE_LINKS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT link.session_id, link.record FROM session_request_links AS link
         JOIN sessions AS owner ON owner.id=link.session_id
         WHERE link.demanded=1 AND owner.state='{}' AND {}",
        <&'static str>::from(SessionState::Active),
        writable_sql("link.session_id")
    )
});

static BY_GRANT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{} AND link.session_id=?1 AND json_extract(link.record,'$.position.grant')=?2",
        *ACTIVE_LINKS
    )
});

static BY_SESSION: LazyLock<String> =
    LazyLock::new(|| projection("session_id = ?1", "session_id = ?1"));
const OPENED_NUMBER: &str = "json_extract(payload, '$.requestNumber') = ?1";
static BY_REQUEST: LazyLock<String> = LazyLock::new(|| projection(OPENED_NUMBER, "url = ?2"));
// Opening receipts contain the host's verified canonical page. A later explicit choice
// takes precedence, including when a session removed the link before retirement.
static OTHER_SESSION: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH candidates AS ({})
         SELECT 1 FROM candidates WHERE session_id<>?3
         GROUP BY session_id
         HAVING COALESCE(
             MAX(CASE WHEN explicit THEN json_extract(payload,'$.linked') END),
             MAX(json_extract(payload,'$.requestUrl')=?2 COLLATE NOCASE))
         LIMIT 1",
        *BY_REQUEST
    )
});
static BY_NUMBER: LazyLock<String> = LazyLock::new(|| {
    projection(
        OPENED_NUMBER,
        "json_extract(record, '$.link.request.number') = ?1",
    )
});
// A transcript receipt permits reopening its own page. It never appears in the link projection.
static HISTORICAL_REQUESTS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT CASE type
           WHEN '{settled}' THEN json_object(
             'url',json_extract(payload,'$.requestUrl'),
             'number',json_extract(payload,'$.requestNumber'),
             'hostKind',json_extract(payload,'$.hostKind'))
           WHEN '{notice}' THEN json_extract(payload,'$.request')
           WHEN '{tool}' THEN json_extract(payload,'$.content.request')
         END FROM {SESSION_EVENTS_TABLE} AS event
         WHERE session_id=?1 AND sequence < ?3 AND {readable}
           AND type IN ('{settled}','{notice}','{tool}') AND json_valid(payload)
           AND ((type='{settled}' AND json_extract(payload,'$.cause')='reviewPosted'
                 AND json_extract(payload,'$.requestNumber')=?2
                 AND json_extract(payload,'$.requestUrl') IS NOT NULL)
             OR (type='{notice}' AND json_extract(payload,'$.kind')='requestUpdated'
                 AND json_extract(payload,'$.request.number')=?2)
             OR (type='{tool}' AND json_extract(payload,'$.senderOrigin')='requestWatch'
                 AND json_extract(payload,'$.content.kind')='requestUpdate'
                 AND json_extract(payload,'$.content.request.number')=?2))",
        readable = outside_skipped_ranges_sql("event"),
        settled = SessionEventType::GitSettled.as_str(),
        notice = SessionEventType::SessionNoticePosted.as_str(),
        tool = SessionEventType::SessionToolUpdated.as_str(),
    )
});

/// The local choice and delivery cursor, including explicit removals. No credentials travel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PortableLink {
    /// The relationship presented in Review.
    pub link: ChangeRequestLink,
    /// False for an explicit removal that masks an older opening.
    pub linked: bool,
    /// A host may reuse a repository path and number. Keep the permanent identity once known.
    pub request_id: Option<HostHandle>,
    /// The hosting account that granted permission to watch or remove a worktree.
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
            request_id: None,
            viewer: None,
            position: watch::Position::default(),
            merged_head: None,
            cleanup_tree: None,
        }
    }

    /// A missing model sign-in suspends this grant. A revoked watch or lost hosting
    /// identity clears it, withdrawing its queued items even before Review reopens.
    pub fn watch_grant(&self) -> Option<QueueItemId> {
        if self.linked
            && self.link.watch == RequestWatch::FollowUp
            && !self.link.merged
            && self.viewer.is_some()
            && self.request_id.is_some()
        {
            self.position.grant
        } else {
            None
        }
    }

    /// Bind the first verified detail to a historical URL. Never silently rebind an existing link.
    pub fn bind_request(&mut self, detail: &ChangeRequestDetail) -> bool {
        if !self.refers_to(detail) {
            return false;
        }
        self.request_id
            .get_or_insert_with(|| detail.review_context.request_id.clone());
        true
    }

    /// An existing watch or cleanup grant requires the original hosting account and request.
    pub fn matches_request(&self, detail: &ChangeRequestDetail) -> bool {
        self.viewer.as_ref() == Some(&detail.review_context.viewer_id)
            && self.request_id.is_some()
            && self.refers_to(detail)
    }

    fn refers_to(&self, detail: &ChangeRequestDetail) -> bool {
        self.request_id
            .as_ref()
            .is_none_or(|id| id == &detail.review_context.request_id)
            && detail.number == self.link.request.number
            && ChangeRequestIdentity::from_url(&detail.url).as_ref() == Some(&self.link.request)
    }

    /// A paused watch can still have independently authorized cleanup.
    pub fn cleanup_pending(&self) -> bool {
        self.link.cleanup == RequestCleanup::Remove && self.link.cleanup_result.is_none()
    }

    /// A settled request stops delivery. Only a confirmed merge can justify cleanup.
    pub fn settle(&mut self, detail: &ChangeRequestDetail) {
        // Repeated host reads cannot move the first confirmed merge onto another commit.
        if self.merged_head.is_some()
            || detail.state == ChangeRequestState::Open
            || !self.bind_request(detail)
        {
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
        self.stop_watching();
    }

    /// Withdraw delivery and its grant without revoking a separate cleanup preference.
    pub fn stop_watching(&mut self) {
        self.link.watch = RequestWatch::Off;
        self.link.paused = false;
        self.position = watch::Position::default();
    }

    /// Remove future permission. Keep the evidence needed to retry a started retirement.
    pub fn revoke_cleanup(&mut self, choice: RequestCleanup) {
        self.link.cleanup = choice;
        if !matches!(
            self.link.cleanup_result,
            Some(RequestCleanupResult::Incomplete { .. })
        ) {
            self.link.cleanup_result = None;
            self.cleanup_tree = None;
            if self.link.watch == RequestWatch::Off {
                self.viewer = None;
            }
        }
    }

    /// Remove only this relationship. The historical opening remains available for navigation.
    pub fn unlink(&mut self) {
        self.linked = false;
        self.stop_watching();
        self.revoke_cleanup(RequestCleanup::Ask);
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
    damage: &DamagedFromSequenceReader,
    session: SessionId,
    request: &ChangeRequestIdentity,
    write: bool,
) -> Result<GitHosting<'a>, HostingError> {
    let selected = request.clone();
    let bound = session_read_bound(damage, &session, None);
    let stored = reads
        .read(ReadLength::Short, move |reader| {
            let mut statement = reader.prepare_cached(&BY_SESSION)?;
            let mut rows = statement.query([session.text().as_str()])?;
            let mut authorized = false;
            while let Some(row) = rows.next()? {
                if let Some(record) = projected(row, bound)?
                    && record.link.request == selected
                {
                    if row.get::<_, bool>(2)? {
                        authorized = record.linked || (!write && authorized);
                    } else {
                        authorized = true;
                    }
                }
            }
            if !authorized && !write {
                let mut history = reader.prepare_cached(&HISTORICAL_REQUESTS)?;
                let mut records = history.query(rusqlite::params![
                    session.text().as_str(),
                    selected.number.get(),
                    bound
                ])?;
                while let Some(row) = records.next()? {
                    let recorded: ChangeRequestIdentity = stored(row, 0)?;
                    if recorded.host_kind == selected.host_kind
                        && ChangeRequestIdentity::from_url(&recorded.url).as_ref()
                            == Some(&selected)
                    {
                        return Ok(true);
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
pub fn portable(
    reader: &Connection,
    session: SessionId,
    damage: &DamagedFromSequenceReader,
) -> Result<Vec<PortableLink>, LinkError> {
    let bound = session_read_bound(damage, &session, None);
    let mut statement = reader.prepare_cached(&BY_SESSION)?;
    let mut rows = statement.query([session.text().as_str()])?;
    let mut links = BTreeMap::new();
    while let Some(row) = rows.next()? {
        if let Some(link) = projected(row, bound)? {
            links.insert(link.link.request.url.0.as_str().to_owned(), link);
        }
    }
    Ok(links.into_values().collect())
}

/// Retirement must also keep a worktree when damage leaves another owner's use uncertain.
/// Only this conservative check and its transactional counterpart can block deletion.
pub(crate) fn shared(
    reader: &Connection,
    session: SessionId,
    request: &ChangeRequestIdentity,
) -> rusqlite::Result<bool> {
    reader.prepare(&OTHER_SESSION)?.exists(rusqlite::params![
        request.number.get(),
        request.url.0.as_str(),
        session.text().as_str()
    ])
}

/// Refuse retirement if another session linked the same request after the idle check.
pub fn require_only_session(session: SessionId, request: &ChangeRequestIdentity) -> WriteStatement {
    WriteStatement {
        sql: OTHER_SESSION.as_str().into(),
        bindings: StatementBindings::Positional(vec![
            i64::try_from(request.number.get())
                .expect("safe request number")
                .into(),
            request.url.0.as_str().to_owned().into(),
            session.to_string().into(),
        ]),
        expected_row_count: Some(0),
    }
}

/// Group results by canonical page before folding explicit choices, so unlinking one number
/// never masks a request in another repository. Fails if SQLite cannot read the projection.
pub fn matching_sessions(
    reader: &Connection,
    number: ChangeRequestNumber,
    exact: Option<&ChangeRequestIdentity>,
    damage: &DamagedFromSequenceReader,
) -> Result<Vec<ChangeRequestSessions>, LinkError> {
    let mut statement = reader.prepare_cached(if exact.is_some() {
        &BY_REQUEST
    } else {
        &BY_NUMBER
    })?;
    let mut rows = match exact {
        Some(request) => {
            statement.query(rusqlite::params![number.get(), request.url.0.as_str()])?
        }
        None => statement.query([number.get()])?,
    };
    let mut groups = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let session = text_column(row, 0, |text| SessionId::new(&text))?;
        if let Some(link) = projected(row, session_read_bound(damage, &session, None))?
            && exact.is_none_or(|request| request == &link.link.request)
        {
            let request = link.link.request;
            let (_, sessions) = groups
                .entry(request.url.0.as_str().to_owned())
                .or_insert_with(|| (request, BTreeSet::new()));
            if link.linked {
                sessions.insert(session);
            } else {
                sessions.remove(&session);
            }
        }
    }
    Ok(groups
        .into_values()
        .filter(|(_, sessions)| !sessions.is_empty())
        .map(|(request, sessions)| ChangeRequestSessions {
            request,
            session_ids: sessions.into_iter().collect(),
        })
        .collect())
}

/// Read only explicit background demand. Plain links and opening events never start a reader.
pub fn demand(reader: &Connection) -> Result<Vec<(SessionId, PortableLink)>, LinkError> {
    let mut statement = reader.prepare_cached(&ACTIVE_LINKS)?;
    let rows = statement.query_map([], |row| {
        let session = text_column(row, 0, |text| SessionId::new(&text))?;
        Ok((session, stored(row, 1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// A grant belongs to one explicit watch. Never reconstruct authority from opening
/// events, an inactive session, a former owner or an ambiguous grant.
pub fn current_watch(
    reader: &Connection,
    session: SessionId,
    grant: QueueItemId,
) -> rusqlite::Result<Option<PortableLink>> {
    let mut statement = reader.prepare_cached(&BY_GRANT)?;
    let mut rows = statement.query([session.to_string(), grant.to_string()])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let record: PortableLink = stored(row, 1)?;
    Ok((rows.next()?.is_none() && record.watch_grant() == Some(grant)).then_some(record))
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
            || record.link.merged && record.request_id.is_none()
            || record.position.grant.is_some() && record.link.watch != RequestWatch::FollowUp
            || record.link.watch == RequestWatch::FollowUp
                && !record.link.paused
                && record.position.grant.is_none()
            || (record.link.watch != RequestWatch::Off
                && (!record.linked
                    || record.link.merged
                    || record.viewer.is_none()
                    || record.request_id.is_none()))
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
        "SELECT session_id, payload, 0 AS explicit, sequence FROM {SESSION_EVENTS_TABLE} AS event
         WHERE type='{}' AND {} AND json_valid(payload)
           AND json_extract(payload, '$.cause')='pullRequestOpened' AND {events}
         UNION ALL
         SELECT session_id, record, 1, NULL FROM session_request_links WHERE {choices}
         ORDER BY explicit",
        SessionEventType::GitSettled.as_str(),
        outside_skipped_ranges_sql("event")
    )
}

fn projected(row: &Row<'_>, bound: i64) -> rusqlite::Result<Option<PortableLink>> {
    if row.get::<_, bool>(2)? {
        return stored(row, 1).map(Some);
    }
    if row.get::<_, i64>(3)? >= bound {
        return Ok(None);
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
