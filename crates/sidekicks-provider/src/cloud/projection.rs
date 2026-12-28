//! Cloud tasks follow their submitting message and the provider's latest report. A task can
//! survive a restart between submission and the first list in which the provider includes it.

use std::borrow::Cow;

use rusqlite::types::Value;
use serde::Deserialize as _;
use sidekicks_contracts::cloud::{
    CloudTaskCheckpointedPayload, CloudTaskLink, CloudTaskUpdatedPayload,
};
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreCompletedPayload, SessionRestoreOutcome, SessionRestoreScope,
    SessionRestoreTarget, SessionRestoredScope, SnapshotId,
};
use sidekicks_store::database::schema::SchemaPart;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::events::projection::{
    ProjectionContradiction, SessionProjection, SessionProjectionFold,
};
use sidekicks_store::events::session::appender::UnsequencedEventEnvelope;

/// The latest state of each task, with the account and the launch details needed by the poll.
/// The submission is discarded once the provider's first report holds those details itself.
pub fn schema_part() -> SchemaPart {
    SchemaPart::new(
        "cloud_tasks",
        "
CREATE TABLE cloud_tasks (
  task_id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  account_id TEXT NOT NULL,
  submitted_at TEXT NOT NULL,
  message_id TEXT NOT NULL,
  submission TEXT,
  work TEXT,
  revision TEXT NOT NULL,
  bring_back_claim TEXT,
  retained_file_count INTEGER CHECK(retained_file_count > 0),
  environment TEXT GENERATED ALWAYS AS
    (coalesce(json_extract(coalesce(work, submission), '$.environmentId'),
              json_extract(coalesce(work, submission), '$.environment'))) VIRTUAL,
  state TEXT GENERATED ALWAYS AS (json_extract(work, '$.state')) VIRTUAL
) STRICT;
CREATE INDEX idx_cloud_tasks_session ON cloud_tasks(session_id, submitted_at, message_id);
CREATE INDEX idx_cloud_tasks_account ON cloud_tasks(account_id, environment);
CREATE INDEX idx_cloud_tasks_poll ON cloud_tasks(account_id, environment)
  WHERE state IS NULL OR state = 'pending';
CREATE UNIQUE INDEX idx_cloud_tasks_claims ON cloud_tasks(revision)
  WHERE bring_back_claim IS NOT NULL;

-- An external send can precede its message. Only the original key can recover its receipt.
CREATE TABLE cloud_submissions (
  session_id TEXT NOT NULL,
  client_idempotency_key TEXT NOT NULL,
  request_digest TEXT NOT NULL,
  task_id TEXT,
  PRIMARY KEY(session_id, client_idempotency_key)
) STRICT, WITHOUT ROWID;
",
    )
}

/// The same projection runs on a live append and on a rebuild of the session's log.
#[derive(Clone, Copy)]
pub struct CloudTasksProjection;

impl SessionProjection for CloudTasksProjection {
    fn name(&self) -> &'static str {
        "cloud_tasks"
    }

    fn event_types(&self) -> &[SessionEventType] {
        &[
            SessionEventType::UserMessageSent,
            SessionEventType::CloudTaskCheckpointed,
            SessionEventType::CloudTaskUpdated,
            SessionEventType::SessionRestoreCompleted,
        ]
    }

    fn clear_statements(&self, session_id: &SessionId) -> Vec<WriteStatement> {
        vec![WriteStatement {
            sql: Cow::Borrowed("DELETE FROM cloud_tasks WHERE session_id = ?"),
            bindings: StatementBindings::Positional(vec![Value::Text(
                session_id.text().as_str().to_owned(),
            )]),
            expected_row_count: None,
        }]
    }

    fn fold(&self, _session_id: &SessionId) -> Box<dyn SessionProjectionFold> {
        Box::new(*self)
    }
}

impl SessionProjectionFold for CloudTasksProjection {
    fn accepts_history(&self) -> bool {
        false
    }

    fn apply(
        &mut self,
        envelope: &EventEnvelope,
        event: &SessionEvent,
        statements: &mut Vec<WriteStatement>,
    ) -> Result<(), ProjectionContradiction> {
        if let SessionEvent::UserMessageSent(sent) = event {
            if let Some(link) = &sent.cloud_task {
                statements.extend(start(
                    envelope.session_id,
                    envelope.id.as_str(),
                    envelope.occurred_at.as_str(),
                    link,
                ));
            }
        } else if let SessionEvent::CloudTaskCheckpointed(checkpoint) = event {
            statements.push(claim(envelope.session_id, envelope.id.as_str(), checkpoint));
        } else if let SessionEvent::CloudTaskUpdated(update) = event {
            statements.push(report(envelope.session_id, envelope.id.as_str(), update));
        } else if let SessionEvent::SessionRestoreCompleted(restored) = event {
            statements.extend(undo(envelope.session_id, restored));
        }
        Ok(())
    }
}

/// The live append's projection, skipping ordinary messages without decoding their bodies.
/// Fails on a malformed cloud or restore payload.
pub fn cloud_statement(
    envelope: &UnsequencedEventEnvelope,
) -> Result<Option<WriteStatement>, serde_json::Error> {
    if envelope.is_historical() {
        return Ok(None);
    }
    let kind = envelope.event_type();
    if kind == SessionEventType::UserMessageSent {
        if let Some(link) = envelope.payload().get("cloudTask") {
            return Ok(start(
                envelope.session_id(),
                envelope.id.as_str(),
                envelope.occurred_at.as_str(),
                &CloudTaskLink::deserialize(link)?,
            ));
        }
    } else if kind == SessionEventType::CloudTaskCheckpointed {
        return Ok(Some(claim(
            envelope.session_id(),
            envelope.id.as_str(),
            &CloudTaskCheckpointedPayload::deserialize(envelope.payload())?,
        )));
    } else if kind == SessionEventType::CloudTaskUpdated {
        return Ok(Some(report(
            envelope.session_id(),
            envelope.id.as_str(),
            &CloudTaskUpdatedPayload::deserialize(envelope.payload())?,
        )));
    } else if kind == SessionEventType::SessionRestoreCompleted {
        return Ok(undo(
            envelope.session_id(),
            &SessionRestoreCompletedPayload::deserialize(envelope.payload())?,
        ));
    }
    Ok(None)
}

fn start(
    session_id: SessionId,
    id: &str,
    at: &str,
    link: &CloudTaskLink,
) -> Option<WriteStatement> {
    let CloudTaskLink::Submitted {
        task_id,
        provider_account_id,
        submission,
    } = link
    else {
        return None;
    };
    let submission = submission.as_ref().map(|submission| {
        serde_json::to_string(submission).expect("the submitted task was serialized in the message")
    });
    Some(WriteStatement {
        sql: Cow::Borrowed(
            "INSERT INTO cloud_tasks
          (task_id, session_id, account_id, message_id, submitted_at, submission, revision)
          VALUES (@task, @session, @account, @message, @at, @submission, @message)",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@task", task_id.as_str()),
            text_binding("@session", session_id.text().as_str()),
            text_binding("@account", provider_account_id.as_str()),
            text_binding("@message", id),
            text_binding("@at", at),
            nullable_text_binding("@submission", submission.as_deref()),
        ]),
        expected_row_count: Some(1),
    })
}

// The event id outlives release and Undo. A delayed apply must not accept an identical
// report after a different application has come and gone. The event owns the plan.
fn claim(
    session_id: SessionId,
    event_id: &str,
    checkpoint: &CloudTaskCheckpointedPayload,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE cloud_tasks SET revision = @event,
                    bring_back_claim = json_extract(@claim, '$.snapshotId')
             WHERE task_id = json_extract(@claim, '$.task.taskId')
               AND revision = json_extract(@claim, '$.revision')
               AND session_id = @session AND session_id = json_extract(@claim, '$.task.sessionId')
               AND work = json_extract(@claim, '$.task') AND state = 'ready'
               AND json_type(work, '$.bringBack') = 'null' AND bring_back_claim IS NULL
               AND json_extract(@claim, '$.attempt') <= json_extract(work, '$.attempts')
               AND json_array_length(@claim, '$.plannedPaths') > 0",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@event", event_id),
            text_binding(
                "@claim",
                &serde_json::to_string(checkpoint).expect("the checkpoint was serialized"),
            ),
            text_binding("@session", session_id.text().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

// A late poll can only advance a task still awaiting a provider result. An application
// can only change bringBack on the report that owns this exact checkpoint.
fn report(
    session_id: SessionId,
    event_id: &str,
    update: &CloudTaskUpdatedPayload,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE cloud_tasks SET work = @work, submission = NULL, bring_back_claim = NULL,
                    revision = coalesce(@import,revision),
                    retained_file_count = @retained
             WHERE task_id = json_extract(@work, '$.taskId')
               AND session_id = @session AND session_id = json_extract(@work, '$.sessionId')
               AND CASE
                 WHEN @import IS NOT NULL THEN
                   state = 'submitted' AND work = @work AND bring_back_claim IS NULL
                   AND @release IS NULL AND @retained IS NULL
                 WHEN bring_back_claim IS NULL THEN
                   (work IS NULL OR state = 'pending')
                   AND @release IS NULL AND @retained IS NULL
                   AND json_extract(@work, '$.bringBack') IS NULL
                 WHEN @release IS NOT NULL THEN
                   bring_back_claim = @release AND work = @work AND @retained IS NULL
                 ELSE
                   bring_back_claim = json_extract(@work, '$.bringBack.snapshotId')
                   AND work = json_set(@work, '$.bringBack', NULL) AND @retained > 0
               END",
        ),
        bindings: StatementBindings::Named(vec![
            nullable_text_binding("@import", update.imported_session_id.map(|_| event_id)),
            text_binding(
                "@work",
                &serde_json::to_string(&update.task)
                    .expect("the cloud work was serialized in its event"),
            ),
            nullable_text_binding(
                "@release",
                update.released_snapshot_id.as_ref().map(SnapshotId::as_str),
            ),
            (
                "@retained".into(),
                update.retained_file_count.map(i64::from).into(),
            ),
            text_binding("@session", session_id.text().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// The exact snapshot and nonzero restore count that can retire a bring-back.
/// Both the file retirement and the projection apply this same receipt rule.
pub fn restored_bring_back(
    restored: &SessionRestoreCompletedPayload,
) -> Option<(&SnapshotId, usize)> {
    let SessionRestoreTarget::BringBack { snapshot_id } = &restored.target else {
        return None;
    };
    let SessionRestoreOutcome::RestoreFinished {
        requested: SessionRestoreScope::Files,
        restored: SessionRestoredScope::Files,
        files: Some(files),
        failures: None,
        ..
    } = &restored.result
    else {
        return None;
    };
    let count = usize::try_from(files.restored_file_count.get()).ok()?;
    (count > 0 && files.skipped.is_empty()).then_some((snapshot_id, count))
}

fn undo(
    session_id: SessionId,
    restored: &SessionRestoreCompletedPayload,
) -> Option<WriteStatement> {
    let (snapshot_id, count) = restored_bring_back(restored)?;
    if session_id != restored.session_id {
        return None;
    }
    Some(WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE cloud_tasks SET work = json_set(work, '$.bringBack', NULL),
                    retained_file_count = NULL
             WHERE session_id = @session AND bring_back_claim IS NULL AND retained_file_count = @n
               AND json_extract(work, '$.bringBack.snapshotId') = @id",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@session", restored.session_id.text().as_str()),
            text_binding("@id", snapshot_id.as_str()),
            (
                "@n".into(),
                sidekicks_contracts::wire::integer::count_bound(count).into(),
            ),
        ]),
        expected_row_count: Some(1),
    })
}
