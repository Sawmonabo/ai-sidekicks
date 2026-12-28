//! The attention projection as `attention.subscribe` serves it: the stored entries, narrowed as the
//! request asks, each with its name, state word, delivery and seen fact composed when it is read;
//! a named session's aggregate, derived from the session's open waits and unseen informational
//! entries and never stored; and for the whole projection, each provider's build the record of
//! builds lists. Nothing here reads an event's payload, so no entry carries a word of what was said
//! in a session; a Notify step's own notice is the one stored text served.
//!
//! An entry is seen when its source event's sequence is at or under its subject's seen mark: the
//! session's for an agent run's or a plan's entry, the workflow run's for a workflow's.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::sync::LazyLock;

use jiff::Timestamp;
use rusqlite::types::{Type, ValueRef};
use rusqlite::{Connection, OptionalExtension as _, Row, named_params};
use sidekicks_contracts::app_link::AppLinkTarget;
use sidekicks_contracts::attention::{
    AttentionBannerState, AttentionId, AttentionItem, AttentionMomentItem, AttentionMomentTrigger,
    AttentionNotifyItem, AttentionProjection, AttentionSeverity, AttentionSubscribeRequest,
    AttentionSubscribeScope, AttentionTrigger, AttentionWebAddressState, DeviceBanner,
    InformationalSeverity, WorkflowNotifyTrigger,
};
use sidekicks_contracts::machine::settings::NotificationKindSwitches;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{
    SessionShape, UNTITLED_CHAT_NAME, UNTITLED_PROJECT_NAME,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{FreeFormText, NonEmptyText, TextError};
use sidekicks_contracts::workflow::definition::document::WorkflowNodeId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::ProviderDescriptorLookup;
use sidekicks_store::database::connection::read_pool::DatabaseReadError;
use sidekicks_store::database::stored_column::{
    closed_word, optional_safe_int_column, optional_text_column, safe_int_column, text_column,
};

use crate::attention::aggregate::{AttentionContributor, derive_session_aggregate};
use crate::attention::changes::{MACHINE_SCOPE_KEY, scope_version};
use crate::attention::gate::allowed_kind;
use crate::attention::moment::{AttentionMoment, AttentionSubject};
use crate::attention::provider_build::provider_build_items;
use crate::attention::retention::seen_entry_sql;
use crate::attention::service::priority;
use crate::attention::service::push::{Windows, notices::collapse_id};

/// The statements the projection read prepares: a session's name, the entries, one entry by its
/// id, a workflow run's name and the provider builds the record lists.
pub const ATTENTION_STATEMENT_CAPACITY: usize = 5;

const WAITING_WORD: &str = "Waiting on you";
const FINISHED_WORD: &str = "Finished";
const FAILED_WORD: &str = "Failed";

// A session's name and its shape, the two its display name reads.
const SESSION_NAME_SQL: &str = "SELECT name, shape FROM sessions WHERE id = @session_id";

// Every entry the request narrows to, newest first. A NULL `@session_id` or `@run_id` narrows
// nothing; a run is an agent run or a workflow run.
static ENTRIES_SQL: LazyLock<String> = LazyLock::new(|| {
    entries_sql(
        "(@session_id IS NULL OR entry.session_id = @session_id)
    AND (@run_id IS NULL OR entry.run_id = @run_id OR entry.workflow_run_id = @run_id)",
    )
});

// The entry `@entry_id`, found by its key.
static ENTRY_SQL: LazyLock<String> = LazyLock::new(|| entries_sql("entry.id = @entry_id"));

// The entries `filter` keeps, newest first, each with its delivery, its seen fact and its
// session's name.
fn entries_sql(filter: &str) -> String {
    format!(
        "SELECT entry.id, entry.moment_id, entry.session_id, entry.run_id,
    entry.workflow_run_id, entry.node_id, entry.trigger, entry.severity, entry.notice_text,
    entry.source_event_id, entry.created_at, entry.resolved_at, delivery.banner_state,
    delivery.web_address_state, delivery.web_address_attempt_count,
    {seen},
    session_row.name, session_row.shape, delivery.push_version, source.sequence,
    COALESCE(delivery.muted_at_decision, session_row.muted_at) IS NOT NULL
  FROM attention_entries AS entry
  JOIN session_events AS source ON source.id = entry.source_event_id
  JOIN sessions AS session_row ON session_row.id = entry.session_id
  LEFT JOIN attention_deliveries AS delivery ON delivery.entry_id = entry.id
  WHERE {filter}
  ORDER BY entry.created_at DESC, entry.id DESC",
        seen = seen_entry_sql("entry", "source.sequence"),
    )
}

// The column of `entries_sql`'s rows an entry's workflow run id is read from.
const WORKFLOW_RUN_ID_COLUMN: usize = 4;

// A workflow run's name, its pinned version's.
const WORKFLOW_NAME_SQL: &str = "SELECT json_extract(version.definition_body, '$.name')
  FROM workflow_runs AS run
  JOIN workflow_versions AS version ON version.id = run.workflow_version_id
  WHERE run.id = @workflow_run_id";

/// Why the attention projection could not be read.
#[derive(Debug, thiserror::Error)]
pub enum AttentionReadError {
    /// The named session is not one this daemon holds (`session.notFound`).
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// SQLite refused the read, or a stored value does not read as its column's.
    #[error("a read of the attention entries failed")]
    Database(#[from] rusqlite::Error),
    /// The read pool is closed, a connection did not open, or the read's blocking task did not
    /// finish.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// A stored Notify entry lacks a member every Notify entry is written with.
    #[error("the stored Notify entry {entry_id} has no {member}")]
    IncompleteNotifyEntry {
        /// The entry.
        entry_id: String,
        /// The member it lacks.
        member: &'static str,
    },
    /// A workflow run an entry names has no row, or its pinned version no name.
    #[error("the workflow run {workflow_run_id} has no name to read")]
    UnnamedWorkflowRun {
        /// The run.
        workflow_run_id: String,
    },
    /// A version the record lists for a provider is one the wire cannot carry.
    #[error("the recorded {member} of {provider} cannot be sent")]
    UnreadableProviderBuild {
        /// The provider.
        provider: String,
        /// Which version: the build or the earlier build.
        member: &'static str,
        /// Why the text was refused.
        #[source]
        source: TextError,
    },
}

impl From<AttentionReadError> for HandlerError {
    /// A session the daemon does not hold answers by its code; a failed read is a fault in the
    /// daemon.
    fn from(error: AttentionReadError) -> Self {
        match error {
            AttentionReadError::Refused(refusal) => Self::Refused(refusal),
            fault @ (AttentionReadError::Database(_)
            | AttentionReadError::Pool(_)
            | AttentionReadError::IncompleteNotifyEntry { .. }
            | AttentionReadError::UnnamedWorkflowRun { .. }
            | AttentionReadError::UnreadableProviderBuild { .. }) => {
                Self::Internal(Box::new(fault))
            }
        }
    }
}

/// The projection `request` asks for, read on `reader` in one snapshot: with no session, every
/// stored entry and then every provider build the record lists of a provider `find_descriptor`
/// finds; a session alone, its entries and its aggregate; a session's `session` scope, the
/// aggregate alone; its `run` scope, that run's entries. Fails with
/// [`AttentionReadError::Refused`] (`session.notFound`) for a named session this daemon holds no
/// row for.
pub fn read_attention_projection(
    reader: &Connection,
    request: &AttentionSubscribeRequest,
    find_descriptor: &ProviderDescriptorLookup,
    machine: Option<&DeviceId>,
) -> Result<AttentionProjection, AttentionReadError> {
    let snapshot = reader.unchecked_transaction()?;
    let session_name = request
        .session_id
        .map(|session_id| {
            read_session_name(&snapshot, &session_id)?
                .map(|name| (session_id, name))
                .ok_or_else(|| AttentionReadError::from(session_not_found(&session_id)))
        })
        .transpose()?;
    // The request's checks hold a run id exactly to the run scope.
    let entries = read_entries(
        &snapshot,
        request.session_id.as_ref(),
        request.run_id.as_ref(),
    )?;
    let (device_banners, device_version) = match machine {
        Some(machine) => (
            device_banners(&entries, machine)?,
            Some(scope_version(&snapshot, MACHINE_SCOPE_KEY)?),
        ),
        None => (Vec::new(), None),
    };
    let mut items = Vec::new();
    if let Some((session_id, name)) = &session_name
        && request.scope != Some(AttentionSubscribeScope::Run)
    {
        items.extend(session_aggregate(*session_id, name, &entries).map(AttentionItem::Moment));
    }
    if request.scope != Some(AttentionSubscribeScope::Session) {
        let mut workflow_names = HashMap::new();
        for entry in entries {
            items.push(item_of(&snapshot, &mut workflow_names, entry)?);
        }
    }
    // A provider's build belongs to no session, so only the whole projection lists it.
    if request.session_id.is_none() {
        items.extend(
            provider_build_items(&snapshot, find_descriptor)?
                .into_iter()
                .map(AttentionItem::ProviderBuild),
        );
    }
    snapshot.commit()?;
    Ok(AttentionProjection {
        items,
        device_banners,
        device_version,
        has_banner_poster: None,
        banner_delivery: None,
    })
}

/// The stored entry `entry_id` as its wire item, with the subject its link opens: its workflow run
/// for a workflow's entry, its session for any other; `None` when no entry has that id. Fails with
/// [`AttentionReadError`] when the read fails or a stored value does not read as its column's.
pub(crate) fn read_attention_entry(
    reader: &Connection,
    entry_id: &str,
) -> Result<Option<(AttentionItem, AppLinkTarget)>, AttentionReadError> {
    let Some(entry) = reader
        .prepare_cached(&ENTRY_SQL)?
        .query_row(named_params! { "@entry_id": entry_id }, StoredEntry::of_row)
        .optional()?
    else {
        return Ok(None);
    };
    let subject = match entry.workflow_run()? {
        Some(workflow_run_id) => AppLinkTarget::WorkflowRun { workflow_run_id },
        None => AppLinkTarget::Session {
            session_id: entry.session_id,
        },
    };
    let item = item_of(reader, &mut HashMap::new(), entry)?;
    Ok(Some((item, subject)))
}

/// The two columns a session's display name is composed from: its name and its shape.
pub struct SessionName {
    name: Option<String>,
    shape: SessionShape,
}

impl SessionName {
    /// The columns starting at `first`: the name and the shape.
    pub fn of_row(row: &Row<'_>, first: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            name: row.get(first)?,
            shape: text_column(row, first + 1, closed_word)?,
        })
    }

    /// The name every attention channel shows for the session: its name, else its shape's untitled
    /// word, never a word of its transcript.
    pub fn display_name(&self) -> NonEmptyText {
        self.name
            .as_ref()
            .and_then(|name| NonEmptyText::new(name.clone()))
            .unwrap_or_else(|| {
                let untitled = match self.shape {
                    SessionShape::Chat => UNTITLED_CHAT_NAME,
                    SessionShape::Project => UNTITLED_PROJECT_NAME,
                };
                NonEmptyText::new(untitled.to_owned()).expect("an untitled word is not empty")
            })
    }
}

/// One stored entry, with its delivery and its seen fact.
struct StoredEntry {
    id: AttentionId,
    moment_id: AttentionId,
    session_id: SessionId,
    run_id: Option<AttentionId>,
    workflow_run_id: Option<AttentionId>,
    node_id: Option<String>,
    trigger: AttentionTrigger,
    severity: AttentionSeverity,
    notice_text: Option<String>,
    source_event_id: AttentionId,
    created_at: WireInstant,
    created_instant: Timestamp,
    resolved_at: Option<WireInstant>,
    banner_state: Option<AttentionBannerState>,
    web_address_state: Option<AttentionWebAddressState>,
    web_address_attempt_count: Option<SafeInt<0>>,
    is_seen: bool,
    session_name: SessionName,
    push_version: Option<SafeInt<1>>,
    sequence: i64,
    is_muted: bool,
}

impl StoredEntry {
    /// A row of `entries_sql`.
    fn of_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: text_column(row, 0, FreeFormText::new)?,
            moment_id: text_column(row, 1, FreeFormText::new)?,
            session_id: text_column(row, 2, |text| SessionId::new(&text))?,
            run_id: optional_text_column(row, 3, FreeFormText::new)?,
            workflow_run_id: optional_text_column(row, WORKFLOW_RUN_ID_COLUMN, FreeFormText::new)?,
            node_id: row.get(5)?,
            trigger: text_column(row, 6, closed_word)?,
            severity: text_column(row, 7, closed_word)?,
            notice_text: row.get(8)?,
            source_event_id: text_column(row, 9, FreeFormText::new)?,
            created_at: text_column(row, 10, WireInstant::try_from)?,
            created_instant: text_column(row, 10, |text| text.parse::<Timestamp>())?,
            resolved_at: optional_text_column(row, 11, WireInstant::try_from)?,
            banner_state: optional_text_column(row, 12, closed_word)?,
            web_address_state: optional_text_column(row, 13, closed_word)?,
            web_address_attempt_count: match row.get_ref(14)? {
                ValueRef::Null => None,
                ValueRef::Integer(_)
                | ValueRef::Real(_)
                | ValueRef::Text(_)
                | ValueRef::Blob(_) => Some(safe_int_column(row, 14)?),
            },
            is_seen: row.get(15)?,
            session_name: SessionName::of_row(row, 16)?,
            push_version: optional_safe_int_column(row, 18)?,
            sequence: row.get(19)?,
            is_muted: row.get(20)?,
        })
    }

    fn workflow_run(&self) -> rusqlite::Result<Option<WorkflowRunId>> {
        self.workflow_run_id
            .as_ref()
            .map(|id| {
                WorkflowRunId::new(id.as_str()).map_err(|failure| {
                    rusqlite::Error::FromSqlConversionFailure(
                        WORKFLOW_RUN_ID_COLUMN,
                        Type::Text,
                        Box::new(failure),
                    )
                })
            })
            .transpose()
    }

    /// The trigger of a run's or a session's own moment, `None` for a Notify step's, the one
    /// other trigger an entry row holds: its table refuses a provider's build.
    fn moment_trigger(&self) -> Option<AttentionMomentTrigger> {
        match self.trigger {
            AttentionTrigger::PendingApproval => Some(AttentionMomentTrigger::PendingApproval),
            AttentionTrigger::PendingInput => Some(AttentionMomentTrigger::PendingInput),
            AttentionTrigger::RunCompleted => Some(AttentionMomentTrigger::RunCompleted),
            AttentionTrigger::RunFailed => Some(AttentionMomentTrigger::RunFailed),
            AttentionTrigger::RequestUpdated => Some(AttentionMomentTrigger::RequestUpdated),
            AttentionTrigger::WorkflowNotify | AttentionTrigger::ProviderBuild => None,
        }
    }
}

// A quiet decision has no push version. Read the same decisions for a live
// device from this projection's snapshot, without reading another device's
// switches or inheriting this computer's desktop banner settings.
fn device_banners(
    entries: &[StoredEntry],
    machine: &DeviceId,
) -> Result<Vec<Vec<DeviceBanner>>, AttentionReadError> {
    let mut windows = Windows::default();
    for entry in entries.iter().rev() {
        let Some(version) = entry.push_version else {
            continue;
        };
        let Some(kind) = allowed_kind(
            true,
            NotificationKindSwitches::ALL_ON,
            entry.trigger,
            entry.is_muted,
            entry.resolved_at.is_some(),
            false,
        ) else {
            continue;
        };
        let subject = entry.workflow_run()?.map_or(
            AttentionSubject::Session(entry.session_id),
            AttentionSubject::WorkflowRun,
        );
        windows.add(
            version.get(),
            subject,
            kind,
            priority(entry.severity, Some(entry.sequence), entry.id.as_str()),
            DeviceBanner {
                decision: version,
                entry_id: entry.id.clone(),
                collapse_id: collapse_id(machine.as_str(), &entry.moment_id),
                kind,
            },
        );
    }
    Ok(windows.ranked().collect())
}

/// An entry's place among the aggregate's contributors, as the session-level choice reads it.
struct Contributor<'entry> {
    contributor: AttentionContributor,
    entry: &'entry StoredEntry,
}

impl Borrow<AttentionContributor> for Contributor<'_> {
    fn borrow(&self) -> &AttentionContributor {
        &self.contributor
    }
}

fn read_session_name(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Option<SessionName>> {
    reader
        .prepare_cached(SESSION_NAME_SQL)?
        .query_row(
            named_params! { "@session_id": session_id.text().as_str() },
            |row| SessionName::of_row(row, 0),
        )
        .optional()
}

fn read_entries(
    reader: &Connection,
    session_id: Option<&SessionId>,
    run_id: Option<&AttentionId>,
) -> rusqlite::Result<Vec<StoredEntry>> {
    let session_id = session_id.map(SessionId::text);
    reader
        .prepare_cached(&ENTRIES_SQL)?
        .query_map(
            named_params! {
                "@session_id": session_id.as_ref().map(UuidText::as_str),
                "@run_id": run_id.map(AttentionId::as_str),
            },
            StoredEntry::of_row,
        )?
        .collect()
}

/// The session's aggregate: its representative's trigger, source event and time, the severity of
/// its open waits and unseen informational entries, no banner state, and `None` when nothing
/// contributes. A Notify step's entry never contributes: it never waits on the person, and the
/// aggregate is a moment of the session's own.
fn session_aggregate(
    session_id: SessionId,
    name: &SessionName,
    entries: &[StoredEntry],
) -> Option<AttentionMomentItem> {
    let contributors: Vec<Contributor<'_>> = entries
        .iter()
        .filter(|entry| {
            entry.session_id == session_id
                && entry.resolved_at.is_none()
                && entry.moment_trigger().is_some()
                && (entry.severity == AttentionSeverity::Actionable || !entry.is_seen)
        })
        .map(|entry| Contributor {
            contributor: AttentionContributor {
                id: entry.id.clone(),
                severity: entry.severity,
                created_at: entry.created_instant,
            },
            entry,
        })
        .collect();
    let (representative, severity) = derive_session_aggregate(&contributors)?;
    let representative = representative.entry;
    let trigger = representative
        .moment_trigger()
        .expect("every contributor is a moment's entry");
    let moment_id = AttentionMoment::Session(session_id).id();
    Some(AttentionMomentItem {
        id: moment_id.clone(),
        moment_id,
        session_id,
        run_id: None,
        workflow_run_id: None,
        trigger,
        severity,
        step_id: None,
        display_name: name.display_name(),
        state_word: moment_word(trigger, representative.notice_text.as_deref()),
        source_event_id: representative.source_event_id.clone(),
        created_at: representative.created_at.clone(),
        resolved_at: None,
        banner_state: None,
        web_address_state: None,
        web_address_attempt_count: None,
        seen: contributors
            .iter()
            .all(|contributor| contributor.entry.is_seen),
    })
}

/// The wire item of a stored entry, its name read from its workflow run's pinned version for a
/// workflow's entry, through `workflow_names`, and from its session for any other.
fn item_of(
    reader: &Connection,
    workflow_names: &mut HashMap<AttentionId, NonEmptyText>,
    entry: StoredEntry,
) -> Result<AttentionItem, AttentionReadError> {
    let workflow_run_id = entry.workflow_run()?;
    let display_name = match &entry.workflow_run_id {
        Some(workflow_run_id) => workflow_name(reader, workflow_names, workflow_run_id)?,
        None => entry.session_name.display_name(),
    };
    let Some(trigger) = entry.moment_trigger() else {
        let incomplete = |member| AttentionReadError::IncompleteNotifyEntry {
            entry_id: entry.id.as_str().to_owned(),
            member,
        };
        let run_id = workflow_run_id.ok_or_else(|| incomplete("workflow run"))?;
        let step_id = entry
            .node_id
            .clone()
            .and_then(WorkflowNodeId::new)
            .ok_or_else(|| incomplete("node"))?;
        let state_word = entry
            .notice_text
            .clone()
            .and_then(NonEmptyText::new)
            .ok_or_else(|| incomplete("notice"))?;
        return Ok(AttentionItem::Notify(AttentionNotifyItem {
            id: entry.id,
            moment_id: entry.moment_id,
            session_id: entry.session_id,
            run_id,
            trigger: WorkflowNotifyTrigger::Value,
            severity: InformationalSeverity::Value,
            step_id,
            display_name,
            state_word,
            source_event_id: entry.source_event_id,
            created_at: entry.created_at,
            resolved_at: entry.resolved_at,
            banner_state: entry.banner_state,
            web_address_state: entry.web_address_state,
            web_address_attempt_count: entry.web_address_attempt_count,
            seen: entry.is_seen,
        }));
    };
    Ok(AttentionItem::Moment(AttentionMomentItem {
        id: entry.id,
        moment_id: entry.moment_id,
        session_id: entry.session_id,
        run_id: entry.run_id.or(entry.workflow_run_id),
        workflow_run_id,
        trigger,
        severity: entry.severity,
        step_id: None,
        display_name,
        state_word: moment_word(trigger, entry.notice_text.as_deref()),
        source_event_id: entry.source_event_id,
        created_at: entry.created_at,
        resolved_at: entry.resolved_at,
        banner_state: entry.banner_state,
        web_address_state: entry.web_address_state,
        web_address_attempt_count: entry.web_address_attempt_count,
        seen: entry.is_seen,
    }))
}

/// The workflow run's name, read once per projection read.
pub(crate) fn workflow_name(
    reader: &Connection,
    workflow_names: &mut HashMap<AttentionId, NonEmptyText>,
    workflow_run_id: &AttentionId,
) -> Result<NonEmptyText, AttentionReadError> {
    if let Some(name) = workflow_names.get(workflow_run_id) {
        return Ok(name.clone());
    }
    let name = reader
        .prepare_cached(WORKFLOW_NAME_SQL)?
        .query_row(
            named_params! { "@workflow_run_id": workflow_run_id.as_str() },
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
        .and_then(NonEmptyText::new)
        .ok_or_else(|| AttentionReadError::UnnamedWorkflowRun {
            workflow_run_id: workflow_run_id.as_str().to_owned(),
        })?;
    workflow_names.insert(workflow_run_id.clone(), name.clone());
    Ok(name)
}

/// What follows the name of a run's or a session's moment.
fn moment_word(trigger: AttentionMomentTrigger, notice: Option<&str>) -> NonEmptyText {
    let word = match trigger {
        AttentionMomentTrigger::PendingApproval | AttentionMomentTrigger::PendingInput => {
            WAITING_WORD
        }
        AttentionMomentTrigger::RunCompleted => FINISHED_WORD,
        AttentionMomentTrigger::RunFailed => FAILED_WORD,
        AttentionMomentTrigger::RequestUpdated => notice.unwrap_or("Request updated"),
    };
    NonEmptyText::new(word.to_owned()).expect("a state word is not empty")
}

#[cfg(test)]
mod tests;
