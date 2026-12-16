//! Cloud tasks follow their submitting message and the provider's latest report. A task can
//! survive a restart between submission and the first list in which the provider includes it.

use std::borrow::Cow;

use rusqlite::types::Value;
use serde::Deserialize as _;
use sidekicks_contracts::cloud::{CloudTaskLink, CloudTaskUpdatedPayload, CloudWork};
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreCompletedPayload, SessionRestoreOutcome, SessionRestoreTarget,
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
  environment TEXT GENERATED ALWAYS AS
    (json_extract(coalesce(work, submission), '$.environment')) VIRTUAL,
  state TEXT GENERATED ALWAYS AS (json_extract(work, '$.state')) VIRTUAL
) STRICT;
CREATE INDEX idx_cloud_tasks_session ON cloud_tasks(session_id, submitted_at, message_id);
CREATE INDEX idx_cloud_tasks_account ON cloud_tasks(account_id, environment);
CREATE INDEX idx_cloud_tasks_poll ON cloud_tasks(account_id, environment)
  WHERE state IS NULL OR state = 'pending';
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
    fn apply(
        &mut self,
        envelope: &EventEnvelope,
        event: &SessionEvent,
        statements: &mut Vec<WriteStatement>,
    ) -> Result<(), ProjectionContradiction> {
        if let SessionEvent::UserMessageSent(sent) = event {
            if let Some(link) = &sent.cloud_task {
                statements.push(start(
                    envelope.session_id,
                    envelope.id.as_str(),
                    envelope.occurred_at.as_str(),
                    link,
                ));
            }
        } else if let SessionEvent::CloudTaskUpdated(update) = event {
            statements.push(report(envelope.session_id, update));
        } else if let SessionEvent::SessionRestoreCompleted(restored) = event {
            statements.extend(undo(restored));
        }
        Ok(())
    }
}

/// The live append's projection, skipping ordinary messages without decoding their bodies.
/// Fails on a malformed cloud or restore payload.
pub fn cloud_statement(
    envelope: &UnsequencedEventEnvelope,
) -> Result<Option<WriteStatement>, serde_json::Error> {
    let kind = envelope.event_type();
    if kind == SessionEventType::UserMessageSent {
        if let Some(link) = envelope.payload().get("cloudTask") {
            return Ok(Some(start(
                envelope.session_id(),
                envelope.id.as_str(),
                envelope.occurred_at.as_str(),
                &CloudTaskLink::deserialize(link)?,
            )));
        }
    } else if kind == SessionEventType::CloudTaskUpdated {
        return Ok(Some(report(
            envelope.session_id(),
            &CloudTaskUpdatedPayload::deserialize(envelope.payload())?,
        )));
    } else if kind == SessionEventType::SessionRestoreCompleted {
        return Ok(undo(&SessionRestoreCompletedPayload::deserialize(
            envelope.payload(),
        )?));
    }
    Ok(None)
}

fn start(session_id: SessionId, id: &str, at: &str, link: &CloudTaskLink) -> WriteStatement {
    let submission = link.submission.as_ref().map(|submission| {
        serde_json::to_string(submission).expect("the submitted task was serialized in the message")
    });
    WriteStatement {
        sql: Cow::Borrowed(
            "INSERT INTO cloud_tasks
          (task_id, session_id, account_id, message_id, submitted_at, submission)
          VALUES (@task, @session, @account, @message, @at, @submission)",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@task", link.task_id.as_str()),
            text_binding("@session", session_id.text().as_str()),
            text_binding("@account", link.provider_account_id.as_str()),
            text_binding("@message", id),
            text_binding("@at", at),
            nullable_text_binding("@submission", submission.as_deref()),
        ]),
        expected_row_count: Some(1),
    }
}

fn report(session_id: SessionId, update: &CloudTaskUpdatedPayload) -> WriteStatement {
    let id = match &update.task {
        CloudWork::Task(task) => &task.task_id,
        CloudWork::FailedTask(task) => &task.task_id,
        CloudWork::Session(session) => &session.task_id,
    };
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE cloud_tasks SET work = @work, submission = NULL
             WHERE task_id = @task AND session_id = @session",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding(
                "@work",
                &serde_json::to_string(&update.task)
                    .expect("the cloud work was serialized in its event"),
            ),
            text_binding("@task", id.as_str()),
            text_binding("@session", session_id.text().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

fn undo(restored: &SessionRestoreCompletedPayload) -> Option<WriteStatement> {
    let SessionRestoreTarget::BringBack { snapshot_id } = &restored.target else {
        return None;
    };
    let SessionRestoreOutcome::RestoreFinished {
        files: Some(files), ..
    } = &restored.result
    else {
        return None;
    };
    if !files.skipped.is_empty() {
        return None;
    }
    Some(WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE cloud_tasks SET work = json_set(work, '$.bringBack', NULL)
             WHERE session_id = @session AND json_extract(work,'$.bringBack.snapshotId') = @id",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@session", restored.session_id.text().as_str()),
            text_binding("@id", snapshot_id.as_str()),
        ]),
        expected_row_count: None,
    })
}
