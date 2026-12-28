//! Where a Codex thread no session streams sits under the threads sessions hold: the automatic
//! reviewer, a `/review` helper or any other sub-agent, found by walking its `parentThreadId` up
//! through Codex's listing of sub-agent threads.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::session::id::SessionId;

use crate::app_server_protocol::{
    THREAD_LIST_METHOD, ThreadListParams, ThreadSortKey, ThreadSourceKind,
};
use crate::session::errors::CodexError;
use crate::transport::connection::{CodexAppServerConnection, CodexPageCursors, read_codex_object};

/// The threads one `thread/list` page asks for.
const THREAD_LIST_PAGE_LIMIT: u32 = 100;

/// The most `thread/list` pages one walk reads before it gives the thread up as not listed.
const THREAD_LIST_MAX_PAGES: usize = 5;

/// Every sub-agent source; Codex lists only interactive threads when the listing names none.
const SUB_AGENT_SOURCE_KINDS: [ThreadSourceKind; 5] = [
    ThreadSourceKind::SubAgent,
    ThreadSourceKind::SubAgentReview,
    ThreadSourceKind::SubAgentCompact,
    ThreadSourceKind::SubAgentThreadSpawn,
    ThreadSourceKind::SubAgentOther,
];

/// Where a Codex thread sits relative to the threads sessions hold.
#[derive(Debug)]
pub(crate) enum CodexThreadPlacement {
    /// A session holds the thread itself, so its stream prices it.
    Streamed,
    /// The thread runs below a thread a session holds.
    BelowSession {
        /// The session holding the ancestor.
        session_id: SessionId,
        /// The held ancestor, the first held thread on the way up.
        session_thread: String,
        /// The thread one hop below the held ancestor on the way up, the thread itself when its
        /// own parent is held.
        child_thread: String,
    },
    /// A native worker carries its own accounting rules.
    Internal(CodexInternalThread),
    /// No held thread was found above the thread.
    Unplaced(CodexUnplacedThread),
}

/// Why a walk found no held thread above a Codex thread.
#[derive(Debug)]
pub(crate) enum CodexUnplacedThread {
    /// A thread on the way up was not in the listing before it ended or the page bound was
    /// reached.
    NotListed,
    /// The way up reached a thread with no parent, which no session holds.
    NoHeldAncestor,
    /// The way up came back to a thread it had already passed.
    Loop,
}

/// One page of the provider's thread index.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadListPage {
    /// The entries in provider order, decoded by each listing's reader.
    pub(crate) data: Vec<Box<RawValue>>,
    /// The continuation to send back. Missing or empty ends the listing.
    pub(crate) next_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedThread {
    id: Option<String>,
    parent_thread_id: Option<String>,
    thread_source: Option<String>,
}

/// An internal thread's parent is not an ordinary helper assignment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexInternalThread {
    /// Work outside any session, even if the provider names a parent.
    Memory,
    /// The review's parent can carry its authoritative response id.
    Guardian(Option<String>),
}

impl CodexInternalThread {
    /// Recognize a provider-owned thread and retain the guardian’s parent when present.
    pub(crate) fn read(source: Option<&str>, parent: Option<&str>) -> Option<Self> {
        match source? {
            "memory_consolidation" => Some(Self::Memory),
            "guardian_review" => Some(Self::Guardian(
                parent.filter(|id| !id.is_empty()).map(str::to_owned),
            )),
            _ => None,
        }
    }
}

/// A sub-agent thread as Codex's listing names it: its id, and when it was made and last updated,
/// in Unix seconds.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexListedThread {
    /// The thread's id.
    pub(crate) id: String,
    /// When it was made, which names the day folder its rollout file is written in.
    pub(crate) created_at: i64,
    /// When it last changed.
    pub(crate) updated_at: i64,
}

/// The sub-agent threads `connection`'s service updated most recently, one listing page of them;
/// an entry that does not read is passed over. Fails as the request fails, and with
/// `CodexError::Transport` for a reply that is not a page.
pub(crate) async fn list_recent_helper_threads(
    connection: &CodexAppServerConnection,
) -> Result<Vec<CodexListedThread>, CodexError> {
    let page = read_thread_list_page(connection, None, ThreadListing::Helpers).await?;
    Ok(page
        .data
        .iter()
        .filter_map(|entry| read_codex_object::<CodexListedThread>(entry.get()))
        .collect())
}

/// Where `thread_id` sits under the threads `session_of` says a session holds on `connection`'s
/// service, read from `thread/list` only when no session holds the thread itself. `session_of` is
/// called between the walk's requests, never across one. Fails as a request fails, and with
/// `CodexError::Transport` for a reply that is not a page or names the cursor it was sent again.
pub(crate) async fn place_codex_thread(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    session_of: impl Fn(&str) -> Option<SessionId>,
) -> Result<CodexThreadPlacement, CodexError> {
    if session_of(thread_id).is_some() {
        return Ok(CodexThreadPlacement::Streamed);
    }
    let mut parent_by_thread: HashMap<String, ListedThread> = HashMap::new();
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    let mut pages_read = 0;
    let mut is_listing_ended = false;
    let mut visited = HashSet::from([thread_id.to_owned()]);
    let mut current = thread_id.to_owned();
    loop {
        let parent = loop {
            if let Some(entry) = parent_by_thread.get(&current) {
                if let Some(worker) = CodexInternalThread::read(
                    entry.thread_source.as_deref(),
                    entry.parent_thread_id.as_deref(),
                ) {
                    return Ok(CodexThreadPlacement::Internal(worker));
                }
                break entry
                    .parent_thread_id
                    .clone()
                    .filter(|parent| !parent.is_empty());
            }
            if is_listing_ended || pages_read == THREAD_LIST_MAX_PAGES {
                return Ok(CodexThreadPlacement::Unplaced(
                    CodexUnplacedThread::NotListed,
                ));
            }
            let page =
                read_thread_list_page(connection, cursor.clone(), ThreadListing::Helpers).await?;
            pages_read += 1;
            let mut unread_threads = 0_usize;
            for entry in page.data {
                let Some(mut listed) = read_codex_object::<ListedThread>(entry.get()) else {
                    unread_threads += 1;
                    continue;
                };
                let Some(id) = listed.id.take() else {
                    unread_threads += 1;
                    continue;
                };
                parent_by_thread.insert(id, listed);
            }
            // A thread on the way up may be among them, so the walk may end not listed.
            if unread_threads > 0 {
                tracing::warn!(
                    unread_threads,
                    page = pages_read,
                    "a Codex thread listing page held threads that did not read"
                );
            }
            cursor = cursors.next(THREAD_LIST_METHOD, page.next_cursor)?;
            is_listing_ended = cursor.is_none();
        };
        let Some(parent) = parent else {
            return Ok(CodexThreadPlacement::Unplaced(
                CodexUnplacedThread::NoHeldAncestor,
            ));
        };
        if let Some(session_id) = session_of(parent.as_str()) {
            return Ok(CodexThreadPlacement::BelowSession {
                session_id,
                session_thread: parent,
                child_thread: current,
            });
        }
        if !visited.insert(parent.clone()) {
            return Ok(CodexThreadPlacement::Unplaced(CodexUnplacedThread::Loop));
        }
        current = parent;
    }
}

/// An ancestry walk needs only ids from the index. Imports also need rollout metadata.
#[derive(Clone, Copy)]
pub(crate) enum ThreadListing<'a> {
    /// Check one conversation that no longer accepts metadata writes.
    Archived(&'a str),
    /// All sub-agent kinds.
    Helpers,
    /// Only descendant helper threads, including those retired to the archive.
    Descendants(&'a str, bool),
    /// The person's own conversations in one of the two stores.
    Interactive {
        /// Whether to list archived conversations.
        archived: bool,
    },
}

/// One page in descending order of activity. Fails if the service cannot supply the listing.
pub(crate) async fn read_thread_list_page(
    connection: &CodexAppServerConnection,
    cursor: Option<String>,
    listing: ThreadListing<'_>,
) -> Result<ThreadListPage, CodexError> {
    let (source_kinds, archived, included_thread_ids) = match listing {
        ThreadListing::Archived(id) => (None, Some(true), Some(vec![id.to_owned()])),
        ThreadListing::Helpers => (Some(SUB_AGENT_SOURCE_KINDS.to_vec()), None, None),
        ThreadListing::Descendants(_, archived) => {
            (Some(SUB_AGENT_SOURCE_KINDS.to_vec()), Some(archived), None)
        }
        ThreadListing::Interactive { archived } => (None, Some(archived), None),
    };
    let params = ThreadListParams {
        ancestor_thread_id: match listing {
            ThreadListing::Descendants(id, _) => Some(id.to_owned()),
            ThreadListing::Archived(_)
            | ThreadListing::Helpers
            | ThreadListing::Interactive { .. } => None,
        },
        archived,
        attached_to_thread_id: None,
        current_account_only: None,
        cursor,
        cwd: None,
        excluded_thread_ids: None,
        include_attached_threads: None,
        included_thread_ids,
        limit: Some(THREAD_LIST_PAGE_LIMIT),
        model_providers: matches!(
            listing,
            ThreadListing::Archived(_) | ThreadListing::Descendants(..)
        )
        .then(Vec::new),
        originators: None,
        parent_thread_id: None,
        project_id: None,
        search_term: None,
        section_id: None,
        sort_direction: None,
        sort_key: Some(ThreadSortKey::UpdatedAt),
        source_kinds,
        use_state_db_only: Some(matches!(listing, ThreadListing::Helpers)),
    };
    let reply = connection.request(THREAD_LIST_METHOD, &params).await?;
    read_codex_object::<ThreadListPage>(reply.get()).ok_or_else(|| CodexError::Transport {
        detail: format!("The Codex app-server \"{THREAD_LIST_METHOD}\" reply carried no page."),
        cause: None,
    })
}
