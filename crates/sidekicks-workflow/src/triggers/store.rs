//! A timer can be replaced or lost without losing its next occurrence. A changed version,
//! disarm or delete invalidates a delivery in the same write as its run.

use std::collections::HashMap;

use rusqlite::{OptionalExtension as _, Row};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::definition::builder::WorkflowWebhookFireOutcome;
use sidekicks_contracts::workflow::definition::content_hash::hash_canonical_json;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowName, WorkflowTriggerNode, WorkflowVersionId,
};
use sidekicks_contracts::workflow::definition::events::WorkflowTriggerArmedPayload;
use sidekicks_contracts::workflow::run::trigger::{WorkflowMissedFire, WorkflowTriggerKind};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::database::writer::WriteError;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};

use super::paused::QueuedFire;
use super::{ArmOutcome, TriggerServices, webhook};
use crate::definitions::versions::history::current_version_guard;
use crate::engine::ports::PortError;

const DEFINITION_SQL: &str = "
    SELECT d.id,d.name,d.provider,json_extract(d.definition_body,'$.trigger'),
    (SELECT id FROM workflow_versions WHERE definition_id=d.id
        ORDER BY version_number DESC LIMIT 1),
    t.node_id,t.config_hash,t.next_fire_at,t.last_fire_at,
    (SELECT COALESCE(MAX(rowid),0) FROM session_events),
    (SELECT value_json FROM workflow_node_state
        WHERE definition_id=d.id AND node_id=t.node_id AND key='event'),
    (SELECT value_json FROM workflow_node_state
        WHERE definition_id=d.id AND node_id=t.node_id AND key='waiting'),
    CASE WHEN t.missed_fire_pending THEN t.last_missed_fire_json END
    FROM workflow_definitions d
    LEFT JOIN workflow_triggers t ON t.definition_id=d.id AND t.enabled=1
    WHERE d.deleted_at IS NULL AND ((?1 IS NULL AND t.node_id IS NOT NULL) OR d.id=?1)";

// The library keeps the last decision across a disarm. Re-enabling the same
// trigger starts a new timer without attaching that history to its first fire.
const ARM_SQL: &str = "INSERT INTO workflow_triggers
    (definition_id,node_id,kind,config_hash,next_fire_at,last_fire_at,
     last_missed_fire_json,missed_fire_pending,enabled)
    SELECT @id,@node,@kind,@hash,@next,@last,@missed,@missed IS NOT NULL,1 FROM workflow_definitions
    WHERE id=@id AND deleted_at IS NULL AND provider IS @provider AND @version=(
        SELECT id FROM workflow_versions WHERE definition_id=@id
        ORDER BY version_number DESC LIMIT 1
    ) ON CONFLICT(definition_id,node_id) DO UPDATE SET
        enabled=1, kind=@kind, config_hash=@hash, next_fire_at=@next, last_fire_at=@last,
        last_missed_fire_json=COALESCE(@missed,CASE WHEN config_hash=@hash THEN last_missed_fire_json END),
        missed_fire_pending=excluded.missed_fire_pending,
        last_skipped_at=CASE WHEN config_hash=@hash THEN last_skipped_at END,
        running_since=CASE WHEN config_hash=@hash THEN running_since END";

// Releasing an older queued start leaves the next fire and its decision intact.
const ADVANCE_SQL: &str = "UPDATE workflow_triggers SET
    next_fire_at=@next,last_fire_at=@last,
    missed_fire_pending=CASE WHEN @due IS @next THEN missed_fire_pending ELSE 0 END,
    last_skipped_at=CASE WHEN @running IS NULL THEN last_skipped_at ELSE @last END,
    running_since=COALESCE(@running,running_since)
    WHERE definition_id=@id AND node_id=@node AND config_hash=@hash AND enabled=1
      AND next_fire_at IS @due AND last_fire_at IS @previous
      AND EXISTS (SELECT 1 FROM workflow_definitions WHERE id=@id
                  AND deleted_at IS NULL AND provider IS @provider)
      AND @version=(SELECT id FROM workflow_versions WHERE definition_id=@id
        ORDER BY version_number DESC LIMIT 1)";

/// One current version with the durable state of its trigger.
pub(super) struct Definition {
    pub(super) id: WorkflowDefinitionId,
    pub(super) name: WorkflowName,
    pub(super) provider: Option<ProviderId>,
    pub(super) version: WorkflowVersionId,
    pub(super) node: WorkflowTriggerNode,
    pub(super) kind: WorkflowTriggerKind,
    pub(super) hash: String,
    pub(super) next: Option<WireInstant>,
    pub(super) last: Option<WireInstant>,
    pub(super) pending_missed_fire: Option<WorkflowMissedFire>,
    pub(super) cursor: i64,
    pub(super) waiting: Option<QueuedFire>,
    unchanged: bool,
}

/// The configuration stored beside a trigger's node id. Fails if its parameters cannot be
/// serialized or represented as canonical JSON.
pub(crate) fn trigger_config_hash(node: &WorkflowTriggerNode) -> Result<String, PortError> {
    let config = serde_json::to_value((&node.kind, node.kind_version, &node.params))?;
    Ok(hash_canonical_json(&config)?.0.as_str().to_owned())
}

impl Definition {
    fn read(row: &Row<'_>) -> Result<Self, PortError> {
        let node: WorkflowTriggerNode = text_column(row, 3, |text| serde_json::from_str(&text))?;
        let kind = closed_word(node.kind.0.as_str().to_owned())?;
        let hash = trigger_config_hash(&node)?;
        let unchanged = row.get::<_, Option<String>>(5)?.as_deref() == Some(node.id.as_str())
            && row.get::<_, Option<String>>(6)?.as_ref() == Some(&hash);
        let mut definition = Self {
            id: text_column(row, 0, |text| WorkflowDefinitionId::new(&text))?,
            name: text_column(row, 1, closed_word)?,
            provider: optional_text_column(row, 2, closed_word)?,
            version: text_column(row, 4, |text| WorkflowVersionId::new(&text))?,
            node,
            kind,
            hash,
            unchanged,
            next: None,
            last: None,
            pending_missed_fire: None,
            cursor: row.get(9)?,
            waiting: None,
        };
        if unchanged {
            definition.next = optional_text_column(row, 7, WireInstant::try_from)?;
            definition.last = optional_text_column(row, 8, WireInstant::try_from)?;
            if let Some(cursor) =
                optional_text_column(row, 10, |text| serde_json::from_str::<i64>(&text))?
            {
                // A log trimmed back past the cursor no longer contains the older events.
                definition.cursor = cursor.min(definition.cursor);
            }
            definition.waiting = optional_text_column(row, 11, |text| serde_json::from_str(&text))?;
            definition.pending_missed_fire =
                optional_text_column(row, 12, |text| serde_json::from_str(&text))?;
        }
        Ok(definition)
    }

    /// Unrelated edits keep the existing watcher and timer.
    pub(super) fn same_trigger(&self, other: &Self) -> bool {
        other.unchanged
            && self.node.id == other.node.id
            && self.hash == other.hash
            && self.node.disabled == other.node.disabled
            && self.provider == other.provider
    }

    /// The guarded cursor change. A stale occurrence rolls its whole transaction back.
    pub(super) fn advance(
        &self,
        at: &WireInstant,
        next: Option<&WireInstant>,
        running: Option<&WireInstant>,
    ) -> WriteStatement {
        WriteStatement {
            sql: ADVANCE_SQL.into(),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", self.id.text().as_str()),
                text_binding("@node", self.node.id.as_str()),
                text_binding("@hash", &self.hash),
                text_binding("@version", self.version.text().as_str()),
                nullable_text_binding("@provider", self.provider.as_ref().map(ProviderId::as_str)),
                nullable_text_binding("@next", next.map(WireInstant::as_str)),
                nullable_text_binding("@due", self.next.as_ref().map(WireInstant::as_str)),
                nullable_text_binding("@previous", self.last.as_ref().map(WireInstant::as_str)),
                text_binding("@last", at.as_str()),
                nullable_text_binding("@running", running.map(WireInstant::as_str)),
            ]),
            expected_row_count: Some(1),
        }
    }

    /// Replaces one cursor or pending occurrence under this node.
    pub(super) fn state(&self, key: &str, value: &str) -> WriteStatement {
        WriteStatement {
            sql: "INSERT INTO workflow_node_state (definition_id,node_id,key,value_json,updated_at)
                VALUES(@id,@node,@key,@value,@now)
                ON CONFLICT(definition_id,node_id,key)
                DO UPDATE SET value_json=@value,updated_at=@now"
                .into(),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", self.id.text().as_str()),
                text_binding("@node", self.node.id.as_str()),
                text_binding("@key", key),
                text_binding("@value", value),
                text_binding("@now", WireInstant::now().as_str()),
            ]),
            expected_row_count: Some(1),
        }
    }

    /// Consumes exactly one pending occurrence in its run’s transaction.
    pub(super) fn clear_state(&self, key: &str) -> WriteStatement {
        WriteStatement {
            sql: "DELETE FROM workflow_node_state WHERE definition_id=@id
                 AND node_id=@node AND key=@key"
                .into(),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", self.id.text().as_str()),
                text_binding("@node", self.node.id.as_str()),
                text_binding("@key", key),
            ]),
            expected_row_count: Some(1),
        }
    }
}

fn clear_state(id: WorkflowDefinitionId) -> WriteStatement {
    WriteStatement {
        sql: "DELETE FROM workflow_node_state WHERE definition_id=@id AND node_id<>''".into(),
        bindings: StatementBindings::Named(vec![text_binding("@id", id.text().as_str())]),
        expected_row_count: None,
    }
}

/// Drops pending fires and the event cursor with the switch, including on a soft delete.
pub(crate) fn disarm_statements(id: WorkflowDefinitionId) -> [WriteStatement; 2] {
    [
        WriteStatement {
            sql: "UPDATE workflow_triggers SET enabled=0,next_fire_at=NULL,missed_fire_pending=0
                 WHERE definition_id=@id"
                .into(),
            bindings: StatementBindings::Named(vec![text_binding("@id", id.text().as_str())]),
            expected_row_count: None,
        },
        clear_state(id),
    ]
}

impl TriggerServices {
    /// Reads the latest version and any armed state of a workflow in the library.
    pub(super) async fn definition(
        &self,
        id: WorkflowDefinitionId,
    ) -> Result<Option<Definition>, PortError> {
        self.pool
            .read(ReadLength::Short, move |connection| {
                let mut statement = connection.prepare_cached(DEFINITION_SQL)?;
                let mut rows = statement.query([id.text().as_str()])?;
                rows.next()?.map(Definition::read).transpose()
            })
            .await
    }

    /// Reads only workflows that remain enabled and in the library.
    pub(super) async fn enabled(
        &self,
    ) -> Result<HashMap<WorkflowDefinitionId, Definition>, PortError> {
        self.pool
            .read(ReadLength::Short, move |connection| {
                let mut statement = connection.prepare_cached(DEFINITION_SQL)?;
                let mut rows = statement.query([rusqlite::types::Null])?;
                let mut definitions = HashMap::new();
                while let Some(row) = rows.next()? {
                    let definition = Definition::read(row)?;
                    definitions.insert(definition.id, definition);
                }
                Ok(definitions)
            })
            .await
    }

    /// Commits the prepared trigger and its event before accepting any occurrence.
    pub(super) async fn save_arm(
        &self,
        definition: &Definition,
        session_id: Option<SessionId>,
    ) -> Result<ArmOutcome, PortError> {
        let id = definition.id;
        let node = &definition.node;
        let mut statements = Vec::new();
        if !definition.unchanged {
            statements.push(clear_state(id));
            statements.push(webhook::settle_waiting(
                id,
                None,
                WorkflowWebhookFireOutcome::Refused,
            ));
            statements.push(WriteStatement {
                sql: "DELETE FROM workflow_triggers WHERE definition_id=@id AND node_id<>@node"
                    .into(),
                bindings: StatementBindings::Named(vec![
                    text_binding("@id", id.text().as_str()),
                    text_binding("@node", node.id.as_str()),
                ]),
                expected_row_count: None,
            });
        }
        // Only the arm statement guards the selected version and provider.
        let arm_index = statements.len();
        statements.push(WriteStatement {
            sql: ARM_SQL.into(),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", id.text().as_str()),
                text_binding("@node", node.id.as_str()),
                text_binding("@kind", node.kind.0.as_str()),
                text_binding("@hash", &definition.hash),
                text_binding("@version", definition.version.text().as_str()),
                nullable_text_binding(
                    "@provider",
                    definition.provider.as_ref().map(ProviderId::as_str),
                ),
                nullable_text_binding("@next", definition.next.as_ref().map(WireInstant::as_str)),
                nullable_text_binding("@last", definition.last.as_ref().map(WireInstant::as_str)),
                nullable_text_binding(
                    "@missed",
                    definition
                        .pending_missed_fire
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()?
                        .as_deref(),
                ),
            ]),
            expected_row_count: Some(1),
        });
        if matches!(
            definition.kind,
            WorkflowTriggerKind::SessionEvent | WorkflowTriggerKind::Error
        ) {
            statements.push(definition.state("event", &definition.cursor.to_string()));
        }
        let failed = |refused, cause: PortError| {
            if refused == Some(arm_index) {
                Ok(ArmOutcome::Changed)
            } else {
                Err(cause)
            }
        };
        if let Some(session_id) = session_id {
            let payload = WorkflowTriggerArmedPayload {
                session_id,
                definition_id: id,
                node_id: node.id.clone(),
            };
            let event = if definition.kind == WorkflowTriggerKind::Schedule {
                SessionEvent::WorkflowScheduleArmed(payload)
            } else {
                SessionEvent::WorkflowTriggerArmed(payload)
            };
            if let Err(error) = self
                .appender
                .append(
                    SessionEventDraft::of_session(session_id, &event)?,
                    SessionEventLinkage {
                        transactional_prelude: statements,
                        ..SessionEventLinkage::default()
                    },
                )
                .await
            {
                return failed(error.refused_statement_index(), error.into());
            }
        } else if let Err(error) = self.writer.write(statements).await {
            // Before the first unattended run there is no session event stream.
            return failed(error.refused_statement_index(), error.into());
        }
        if !definition.unchanged && definition.kind == WorkflowTriggerKind::Webhook {
            self.engine
                .definitions
                .changes_for_clients
                .webhook(Some(id));
        }
        Ok(ArmOutcome::Armed(definition.next.clone()))
    }

    /// Drops the trigger, cursor and pending fires together. A concurrent edit must not
    /// let a decision about the previous version disarm the new one.
    pub(super) async fn disarm(
        &self,
        id: WorkflowDefinitionId,
        version: WorkflowVersionId,
    ) -> Result<(), HandlerError> {
        let mut statements = vec![current_version_guard(id, version)];
        statements.extend(disarm_statements(id));
        statements.push(webhook::settle_waiting(
            id,
            None,
            WorkflowWebhookFireOutcome::Disabled,
        ));
        let results = match self.writer.write(statements).await {
            Ok(results) => results,
            Err(WriteError::Refused {
                statement_index: 0, ..
            }) => {
                return Err(super::unarmable(super::WORKFLOW_CHANGED));
            }
            Err(error) => return Err(HandlerError::Internal(Box::new(error))),
        };
        if results.last().is_some_and(|result| result.row_count != 0) {
            self.engine
                .definitions
                .changes_for_clients
                .webhook(Some(id));
        }
        Ok(())
    }

    /// Finds the first unfinished run even when a newer version has been saved.
    pub(super) async fn running(
        &self,
        id: WorkflowDefinitionId,
    ) -> Result<Option<WireInstant>, PortError> {
        self.pool
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(
                        "SELECT r.started_at FROM workflow_runs r
                JOIN workflow_versions v ON v.id=r.workflow_version_id
                WHERE v.definition_id=?1 AND r.finished_at IS NULL ORDER BY r.started_at LIMIT 1",
                    )?
                    .query_row([id.text().as_str()], |row| {
                        text_column(row, 0, WireInstant::try_from)
                    })
                    .optional()?)
            })
            .await
    }
}
