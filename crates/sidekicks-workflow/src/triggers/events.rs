//! Session event filters follow committed rows. The writer's callback only wakes the worker.
//! Each trigger resumes after its own cursor, including after a restart.

use std::error::Error;
use std::sync::{Arc, LazyLock};

use serde::Deserialize;
use serde_json::{Value, json};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::trigger::{
    WorkflowRunChainPlace, WorkflowStartedBy, WorkflowTriggerKind,
};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::events::session::followers::{FollowerAttachment, SessionEventFollowers};
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;
use tokio::sync::{Notify, watch};

use super::{Armed, Definition, Source, TriggerServices, Worker, delivery::Occurrence};
use crate::engine::ports::PortError;

const PAGE: usize = 32;
const EVENTS: &[SessionEventType] = &[
    SessionEventType::AgentRunCompleted,
    SessionEventType::AgentRunInterrupted,
    SessionEventType::AgentRunFailed,
    SessionEventType::ApprovalApproved,
    SessionEventType::ApprovalRejected,
    SessionEventType::ArtifactPublished,
    SessionEventType::WorkflowRunCompleted,
    SessionEventType::WorkflowRunFailed,
    SessionEventType::WorkflowRunCanceled,
    SessionEventType::WorkflowRunCrashed,
];

static PAGE_SQL: LazyLock<String> = LazyLock::new(|| {
    let types = EVENTS
        .iter()
        .map(|kind| format!("'{}'", kind.as_str()))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "SELECT rowid,session_id,sequence FROM session_events
         WHERE rowid>?1 AND historical=0 AND type IN ({types})
         ORDER BY rowid LIMIT {PAGE}"
    )
});

// Read only eligible rows. In particular, no JSON join may inspect an unreadable payload.
static EVENTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH eligible AS MATERIALIZED (
            SELECT event.rowid,event.type,event.session_id,event.occurred_at,event.payload,
                   event.run_id,event.workflow_run_id
            FROM session_events event
            WHERE event.rowid IN (SELECT value FROM json_each(?1)) AND {readable}
         )
         SELECT event.rowid,event.type,event.session_id,event.occurred_at,event.payload,
                source.id,source.chain_root_run_id,version.definition_id,
                EXISTS (SELECT 1 FROM workflow_runs member
                        WHERE member.chain_root_run_id=source.chain_root_run_id
                        AND member.chain_from_error=1)
            FROM eligible event
            LEFT JOIN runs agent ON agent.run_id=event.run_id
            LEFT JOIN approval_requests approval
                ON approval.id=json_extract(event.payload,'$.approvalRequestId')
            LEFT JOIN workflow_runs source ON source.id=COALESCE(event.workflow_run_id,
                json_extract(event.payload,'$.workflowRunId'),
                agent.parent_run_id,approval.workflow_run_id)
            LEFT JOIN workflow_versions version ON version.id=source.workflow_version_id
            ORDER BY event.rowid",
        readable = outside_skipped_ranges_sql("event")
    )
});

/// Wakes event readers, chain waits and webhook replies only after the write commits.
pub(super) fn attach(
    followers: &Arc<SessionEventFollowers>,
    events: Arc<Notify>,
    chains: Arc<Notify>,
    finished: watch::Sender<()>,
) -> FollowerAttachment {
    followers.follow_all(move |event| {
        let kind = event.envelope.event_type();
        if matches!(
            kind,
            SessionEventType::WorkflowRunCompleted
                | SessionEventType::WorkflowRunFailed
                | SessionEventType::WorkflowRunCanceled
                | SessionEventType::WorkflowRunCrashed
                | SessionEventType::WorkflowRunDeleted
        ) {
            finished.send_replace(());
        }
        if matches!(
            kind,
            SessionEventType::WorkflowGateResolved | SessionEventType::WorkflowRunDeleted
        ) {
            chains.notify_one();
        }
        if EVENTS.contains(&kind)
            || matches!(
                kind,
                SessionEventType::WorkflowGateResolved | SessionEventType::WorkflowRunDeleted
            )
        {
            events.notify_one();
        }
        Ok(())
    })
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Category {
    RunFinished,
    ApprovalResolved,
    ArtifactPublished,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Scope {
    #[default]
    EveryWorkflow,
    OneWorkflow,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Options {
    event_types: Option<Vec<Category>>,
    scope: Scope,
    definition_id: Option<WorkflowDefinitionId>,
}

/// A session event selection or the workflows watched for errors.
pub(super) struct Filter {
    categories: Vec<Category>,
    errors: bool,
    source: Option<WorkflowDefinitionId>,
}

struct Event {
    row: i64,
    kind: SessionEventType,
    session: SessionId,
    at: WireInstant,
    payload: Value,
    run: Option<WorkflowRunId>,
    root: Option<WorkflowRunId>,
    source: Option<WorkflowDefinitionId>,
    from_error: bool,
}

impl Filter {
    /// Reads the event selection while arming, before the cursor is installed.
    pub(super) fn read(definition: &Definition) -> Result<Self, String> {
        let options: Options = super::parameters(&definition.node.params)?;
        let errors = definition.kind == WorkflowTriggerKind::Error;
        let source = if errors && matches!(options.scope, Scope::OneWorkflow) {
            Some(
                options
                    .definition_id
                    .ok_or("Choose a workflow to watch for failures.")?,
            )
        } else {
            None
        };
        let categories = options
            .event_types
            .unwrap_or_else(|| vec![Category::RunFinished]);
        if !errors && categories.is_empty() {
            return Err("Choose at least one event type.".into());
        }
        Ok(Self {
            categories,
            errors,
            source,
        })
    }

    fn occurrence(&self, definition: WorkflowDefinitionId, event: Event) -> Option<Occurrence> {
        if event.kind == SessionEventType::WorkflowRunFailed && event.payload["outcome"] != "ended"
        {
            return None;
        }
        let category = if matches!(
            event.kind,
            SessionEventType::ApprovalApproved | SessionEventType::ApprovalRejected
        ) {
            Category::ApprovalResolved
        } else if event.kind == SessionEventType::ArtifactPublished {
            Category::ArtifactPublished
        } else {
            Category::RunFinished
        };
        let (started_by, input) = if self.errors {
            if event.kind != SessionEventType::WorkflowRunFailed
                || event.from_error
                || event.source == Some(definition)
                || self.source.is_some() && self.source != event.source
            {
                return None;
            }
            let parent_workflow_run_id = event.run?;
            (
                WorkflowStartedBy::ParentWorkflow {
                    parent_workflow_run_id,
                },
                json!({"workflowRunId":parent_workflow_run_id,"error":event.payload["error"],
                    "lastNode":event.payload["endingStep"]["nodeId"]}),
            )
        } else {
            if !self.categories.contains(&category) {
                return None;
            }
            (
                WorkflowStartedBy::SessionEvent {
                    session_id: event.session,
                },
                json!({
                    "sessionId":event.session,"type":event.kind.as_str(),
                    "occurredAt":event.at,"payload":event.payload,
                }),
            )
        };
        let chain = match event.root {
            Some(chain_root_run_id) => WorkflowRunChainPlace::Joins {
                chain_root_run_id,
                is_from_error: self.errors,
            },
            None => WorkflowRunChainPlace::Starts {},
        };
        Some(Occurrence {
            at: event.at,
            started_by,
            input,
            chain,
            event: Some(event.row),
        })
    }
}

// A whole page can be unreadable. Continue from the last scanned position even then.
struct EventPage {
    through: i64,
    scanned: usize,
    events: Vec<Event>,
}

impl TriggerServices {
    async fn events(&self, cursor: i64) -> Result<EventPage, PortError> {
        let damaged = Arc::clone(&self.read_damaged_from_sequence);
        self.pool
            .read(ReadLength::Short, move |connection| {
                let mut positions = connection.prepare_cached(PAGE_SQL.as_str())?;
                let mut rows = positions.query([cursor])?;
                let mut page = EventPage {
                    through: cursor,
                    scanned: 0,
                    events: Vec::new(),
                };
                let mut eligible = Vec::new();
                while let Some(row) = rows.next()? {
                    page.through = row.get(0)?;
                    page.scanned += 1;
                    let session = text_column(row, 1, |text| SessionId::new(&text))?;
                    if row.get::<_, i64>(2)? < session_read_bound(&*damaged, &session, None) {
                        eligible.push(page.through);
                    }
                }
                if eligible.is_empty() {
                    return Ok(page);
                }
                page.events = connection
                    .prepare_cached(EVENTS_SQL.as_str())?
                    .query_map([serde_json::to_string(&eligible)?], |row| {
                        Ok(Event {
                            row: row.get(0)?,
                            kind: text_column(row, 1, closed_word)?,
                            session: text_column(row, 2, |text| SessionId::new(&text))?,
                            at: text_column(row, 3, WireInstant::try_from)?,
                            payload: text_column(row, 4, |text| serde_json::from_str(&text))?,
                            run: optional_text_column(row, 5, |text| WorkflowRunId::new(&text))?,
                            root: optional_text_column(row, 6, |text| WorkflowRunId::new(&text))?,
                            source: optional_text_column(row, 7, |text| {
                                WorkflowDefinitionId::new(&text)
                            })?,
                            from_error: row.get(8)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(page)
            })
            .await
    }
}

impl Armed {
    async fn page(
        &mut self,
        services: &TriggerServices,
        filter: &Filter,
    ) -> Result<bool, PortError> {
        let EventPage {
            through: cursor,
            scanned,
            events,
        } = services.events(self.definition.cursor).await?;
        for event in events {
            let Some(fire) = filter.occurrence(self.definition.id, event) else {
                continue;
            };
            if let Err(error) = self.deliver(services, fire, None).await {
                if !super::paused::refused(&error) {
                    // No cursor can pass an uncommitted occurrence.
                    return Err(error);
                }
                tracing::error!(id = %self.definition.id, error = error.as_ref() as &(dyn Error + 'static), "a session event was refused");
            }
        }
        if cursor != self.definition.cursor {
            services
                .writer
                .write(vec![self.definition.state("event", &cursor.to_string())])
                .await?;
            self.definition.cursor = cursor;
        }
        Ok(scanned == PAGE)
    }
}

impl Worker {
    /// Rechecks pending overlap waits and consumes one bounded page per event trigger.
    pub(super) async fn deliver_events(&mut self) {
        for armed in self.armed.values_mut() {
            if self.stop.is_cancelled() {
                break;
            }
            if armed.retry {
                continue;
            }
            if let Err(error) = armed.release_wait(&self.services).await {
                armed.retry = true;
                self.retry.schedule();
                tracing::error!(id = %armed.definition.id, error = error.as_ref() as &(dyn Error + 'static), "a waiting trigger could not start");
            }
            if let Source::Events(filter) = &armed.source {
                let filter = Arc::clone(filter);
                match armed.page(&self.services, &filter).await {
                    Ok(true) => self.events.notify_one(),
                    Ok(false) => {}
                    Err(error) => {
                        armed.retry = true;
                        self.retry.schedule();
                        tracing::error!(
                            id = %armed.definition.id, error = error.as_ref() as &(dyn Error + 'static),
                            "a workflow could not follow session events"
                        );
                    }
                }
            }
        }
    }
}
