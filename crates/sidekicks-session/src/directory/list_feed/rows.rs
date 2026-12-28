//! The `sessions` rows as list entries: one statement names every fact a row draws, its group's
//! name, project, activity and a chat's document count among them, read a page at a time for the
//! opening list and by id for the sessions that changed.

use std::collections::HashMap;
use std::sync::Mutex;

use rusqlite::{Connection, Row, named_params};
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::directory::{
    ConversationStatus, SessionActivity, SessionExchange, SessionListChatEntry, SessionListDamage,
    SessionListEntry, SessionListGroup, SessionListProjectEntry,
};
use sidekicks_contracts::session::groups::SessionGroupId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{SessionShape, SessionState};
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, place_column, safe_int_column, text_column,
};
use sidekicks_workspace::git::worktree::occupancy::session_worktree_sql;
use sidekicks_workspace::git::worktree::reads::tree_name_of;
use sidekicks_workspace::project::records::session_project_sql;

use crate::directory::lookups::{listed_session, unfinished_create_sql};
use crate::directory::run_activity::session_activity_sql;
use crate::messaging::exchanges::exchange_name;
use crate::plan_holds::PlanHolds;

/// The statements the list's reads prepare, counted into the read pool's statement capacity.
pub const SESSION_LIST_ROWS_STATEMENT_CAPACITY: usize = 2;

/// The rows one read of the opening list takes, so no read holds a connection for the whole list.
pub(super) const OPENING_READ_PAGE_ROWS: usize = 500;

type HistoryDamage = dyn Fn(&SessionId) -> Option<SessionListDamage> + Send + Sync;

/// One observation of the independent owner and the saved binding it covers.
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct ConversationReading {
    pub(super) status: Option<ConversationStatus>,
    pub(super) terminal: Option<RuntimeBindingId>,
}

/// The list's two row reads, their SQL composed once with the condition under which a session
/// reads as waiting on a plan's card.
pub(super) struct ListRowSql {
    page: String,
    some: String,
    history_damage: Box<HistoryDamage>,
    pub(super) conversations: Mutex<HashMap<SessionId, ConversationReading>>,
}

impl ListRowSql {
    /// The reads, with the waiting-plan condition `plan_holds` answers.
    pub(super) fn new(
        plan_holds: &dyn PlanHolds,
        history_damage: impl Fn(&SessionId) -> Option<SessionListDamage> + Send + Sync + 'static,
    ) -> Self {
        // One session's list facts and the row's position in the table, which the opening read
        // pages by. A chat's document count is kept on the row of the managed mount it holds, so
        // every chat holding one folder lists its one count and no folder is walked here.
        let row = format!(
            "SELECT s.rowid, s.id, s.shape, s.state, s.name, s.first_message_preview, s.branch,
                s.pinned_at, s.muted_at, s.last_activity_at, g.id, g.name,
                {} AS project_id,
                {} AS activity,
                (SELECT mount.document_count FROM current_managed_folders AS hold
                   JOIN repo_mounts AS mount ON mount.id = hold.repo_mount_id
                  WHERE hold.session_id = s.id) AS document_count,
                s.work_started_at, s.workflow_definition_id, s.place,
                peer.id AS exchange_peer_id, peer.name, peer.shape,
                pair.messages_since_user_wrote, pair.latest_event_id,
                {} AS unfinished, {} AS linked_checkout, {} AS writable
           FROM sessions AS s LEFT JOIN session_groups AS g ON g.id = s.group_id
           LEFT JOIN session_exchanges AS pair ON pair.rowid = (
             SELECT e.rowid FROM session_exchanges e
               WHERE e.session_id = s.id OR e.peer_session_id = s.id
               ORDER BY e.updated_at DESC, e.rowid DESC LIMIT 1)
           LEFT JOIN sessions AS peer ON peer.id =
             CASE WHEN pair.session_id = s.id THEN pair.peer_session_id ELSE pair.session_id END",
            session_project_sql("s.id"),
            session_activity_sql(
                "s.id",
                "s.last_run_outcome",
                &plan_holds.waiting_plan_sql("s.id")
            ),
            unfinished_create_sql("s.id", "s.state"),
            session_worktree_sql("s.id"),
            sidekicks_store::events::session::ownership::writable_sql("s.id"),
        );
        Self {
            history_damage: Box::new(history_damage),
            conversations: Mutex::default(),
            page: format!("{row} WHERE s.rowid > @after ORDER BY s.rowid LIMIT @limit"),
            some: format!("{row} WHERE s.id IN (SELECT value FROM json_each(@sessionIds))"),
        }
    }

    /// The rows after `after_position` in table order, at most [`OPENING_READ_PAGE_ROWS`]. Fails
    /// when SQLite refuses the read or a stored column does not read as its type.
    pub(super) fn read_list_page(
        &self,
        connection: &Connection,
        after_position: i64,
    ) -> rusqlite::Result<Vec<SessionListRow>> {
        let limit = i64::try_from(OPENING_READ_PAGE_ROWS).expect("a page's row count fits i64");
        connection
            .prepare_cached(&self.page)?
            .query_map(
                named_params! { "@after": after_position, "@limit": limit },
                |row| row_of(row, self),
            )?
            .collect()
    }

    /// The rows of `session_ids` that exist; a purged session has none. Fails as
    /// [`ListRowSql::read_list_page`] does.
    pub(super) fn read_list_rows(
        &self,
        connection: &Connection,
        session_ids: &[SessionId],
    ) -> rusqlite::Result<Vec<SessionListRow>> {
        let ids: Vec<String> = session_ids.iter().map(SessionId::to_string).collect();
        let ids = serde_json::to_string(&ids).expect("a list of strings writes as JSON");
        connection
            .prepare_cached(&self.some)?
            .query_map(named_params! { "@sessionIds": ids }, |row| {
                row_of(row, self)
            })?
            .collect()
    }
}

/// One `sessions` row as the list reads it: the session, its entry, and the row's position.
pub(super) struct SessionListRow {
    /// The row's position in the table.
    pub(super) row_position: i64,
    /// The session.
    pub(super) session_id: SessionId,
    /// Its entry, absent for a project session with no project or a workflow reservation.
    pub(super) entry: Option<SessionListEntry>,
}

fn row_of(row: &Row<'_>, facts: &ListRowSql) -> rusqlite::Result<SessionListRow> {
    let session_id = text_column(row, 1, |text| SessionId::new(&text))?;
    let shape: SessionShape = text_column(row, 2, closed_word)?;
    let name = optional_text_column(row, 4, FreeFormText::new)?;
    let first_message_preview = optional_text_column(row, 5, FreeFormText::new)?;
    let state = text_column(row, 3, closed_word)?;
    let frozen = !row.get::<_, bool>("writable")?;
    let history_damage = (facts.history_damage)(&session_id).map(Box::new);
    let ConversationReading {
        status: conversation,
        terminal,
    } = lock(&facts.conversations)
        .get(&session_id)
        .cloned()
        .unwrap_or_default();
    let is_create_unfinished = row.get::<_, bool>("unfinished")?.then(True::default);
    let activity = text_column(row, 13, closed_word)?;
    let pinned_at = optional_text_column(row, 7, WireInstant::try_from)?;
    let muted = row.get::<_, Option<String>>(8)?.is_some();
    let last_activity_at = text_column(row, 9, WireInstant::try_from)?;
    // The start stands only while the activity, a plan's card included, reads work or a wait.
    let work_started_at = match activity {
        SessionActivity::Running | SessionActivity::Waiting => {
            optional_text_column(row, 15, WireInstant::try_from)?
        }
        SessionActivity::Done | SessionActivity::Failed | SessionActivity::Idle => None,
    };
    // Stamped at the read; each emission stamps its own send.
    let activity_renewed_at = WireInstant::now();
    let workflow_definition_id =
        optional_text_column(row, 16, |id| WorkflowDefinitionId::new(&id))?;
    let place = place_column(row, 17)?;
    let peer = row.as_ref().column_index("exchange_peer_id")?;
    let exchange = match optional_text_column(row, peer, |id| SessionId::new(&id))? {
        None => None,
        Some(peer_session_id) => Some(SessionExchange {
            peer_session_id,
            peer_name: exchange_name(row, peer + 1)?,
            message_count: safe_int_column(row, peer + 3)?,
            latest_event_id: text_column(row, peer + 4, FreeFormText::new)?,
        }),
    };
    let listed = listed_session(
        shape,
        !matches!(row.get_ref(12)?, rusqlite::types::ValueRef::Null),
        workflow_definition_id.is_some(),
        is_create_unfinished.is_some(),
    );
    let entry = match shape {
        _ if !listed => None,
        SessionShape::Chat => Some(SessionListEntry::Chat(SessionListChatEntry {
            place,
            workflow_definition_id,
            session_id,
            name,
            first_message_preview,
            state,
            frozen,
            is_create_unfinished,
            history_damage,
            conversation,
            activity,
            activity_renewed_at,
            pinned_at,
            muted,
            exchange,
            last_activity_at,
            work_started_at,
            document_count: row
                .get::<_, Option<i64>>(14)?
                .map(|count| stored_count(count, 14))
                .transpose()?,
        })),
        SessionShape::Project => {
            match optional_text_column(row, 12, |text| ProjectId::new(&text))? {
                None => None,
                Some(project_id) => {
                    let checkout = row.as_ref().column_index("linked_checkout")?;
                    let (worktree_name, worktree_base) =
                        match optional_text_column(row, checkout, |text| {
                            serde_json::from_str::<(std::path::PathBuf, _)>(&text)
                        })? {
                            Some((path, base)) => (
                                Some(tree_name_of(&path).map_err(|error| {
                                    rusqlite::Error::FromSqlConversionFailure(
                                        checkout,
                                        rusqlite::types::Type::Text,
                                        Box::new(error),
                                    )
                                })?),
                                base,
                            ),
                            None => (None, None),
                        };
                    let group =
                        match optional_text_column(row, 10, |text| SessionGroupId::new(&text))? {
                            None => None,
                            Some(group_id) => Some(SessionListGroup {
                                group_id,
                                name: text_column(row, 11, FreeFormText::new)?,
                            }),
                        };
                    Some(SessionListEntry::Project(SessionListProjectEntry {
                        terminal_binding_id: terminal.filter(|_| {
                            state == SessionState::Active
                                && !frozen
                                && history_damage.is_none()
                                && is_create_unfinished.is_none()
                                && workflow_definition_id.is_none()
                                && !matches!(
                                    activity,
                                    SessionActivity::Running | SessionActivity::Waiting
                                )
                        }),
                        place,
                        workflow_definition_id,
                        session_id,
                        name,
                        first_message_preview,
                        state,
                        frozen,
                        is_create_unfinished,
                        history_damage,
                        conversation,
                        activity,
                        activity_renewed_at,
                        pinned_at,
                        muted,
                        exchange,
                        last_activity_at,
                        work_started_at,
                        project_id,
                        branch: optional_text_column(row, 6, FreeFormText::new)?,
                        worktree_name,
                        worktree_base,
                        group,
                    }))
                }
            }
        }
    };
    Ok(SessionListRow {
        row_position: row.get(0)?,
        session_id,
        entry,
    })
}

// A stored count as the wire carries it; a negative one fails the read.
fn stored_count(count: i64, index: usize) -> rusqlite::Result<SafeInt<0>> {
    u64::try_from(count)
        .ok()
        .and_then(SafeInt::new)
        .ok_or(rusqlite::Error::IntegralValueOutOfRange(index, count))
}
