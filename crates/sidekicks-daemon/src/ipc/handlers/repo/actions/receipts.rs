//! Session-scoped recovery for the progress stream. A command is marked running
//! before dispatch. A daemon that lost the process must never infer a safe retry.

use std::borrow::Cow;

use rusqlite::{OptionalExtension as _, params};
use sidekicks_contracts::git::local::{
    GitActCommand, GitActCommandState, GitActFrame, GitActId, GitActRetryPoint,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_session::directory::lookups::session_exists_statement;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::StoredJsonFault;
use sidekicks_store::database::writer::WriteError;
use sidekicks_workspace::git::actions::{ActionError, Settlement};
use tokio::sync::watch;

use super::{Actions, frame, read_failure, unavailable};

pub(super) struct Receipt {
    pub(super) preview_key: NonEmptyText,
    pub(super) expected_key: NonEmptyText,
    pub(super) frame: GitActFrame,
}

impl Actions {
    pub(super) async fn progress(
        &self,
        session: SessionId,
        act: GitActId,
    ) -> Result<watch::Receiver<GitActFrame>, HandlerError> {
        // A reservation racing a reconnect cannot appear as a lost process
        // between the in-memory lookup and the saved progress read.
        let active = self.active.lock().await;
        if let Some(latest) = active.get(&(session, act)) {
            return Ok(latest.clone());
        }
        let receipt = self.receipt(session, act).await?;
        drop(active);
        Ok(watch::channel(receipt.frame).1)
    }

    pub(super) async fn receipt(
        &self,
        session: SessionId,
        act: GitActId,
    ) -> Result<Receipt, HandlerError> {
        let (original, expected, progress, retried) = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let row = reader.query_row(
                    "SELECT preview_key, expected_key, progress, retried FROM session_git_actions
                     WHERE session_id=? AND act_id=?",
                    params![session.text().as_str(), act.text().as_str()],
                    |row| Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, bool>(3)?,
                    )),
                ).optional()?;
                Ok::<_, ActionError>(row)
            })
            .await
            .map_err(read_failure)?
            .ok_or_else(|| unavailable("Git action not found"))?;
        let mut commands: Vec<GitActCommand> = serde_json::from_str(&progress)
            .map_err(StoredJsonFault::from)
            .map_err(read_failure)?;
        let invalid = || read_failure(ActionError::Invalid);
        if commands.is_empty() {
            return Err(invalid());
        }
        for (index, command) in commands.iter_mut().enumerate() {
            if usize::try_from(command.index.get()).ok() != Some(index) {
                return Err(invalid());
            }
            if command.state == GitActCommandState::Running {
                command.state = GitActCommandState::Failed;
                command.output = Some("Couldn't confirm whether the command finished. Check the branch or request before trying again.".to_owned());
                command.retryable = false;
            }
            if retried {
                command.retryable = false;
            }
        }
        Ok(Receipt {
            preview_key: NonEmptyText::new(original).ok_or_else(invalid)?,
            expected_key: NonEmptyText::new(expected).ok_or_else(invalid)?,
            frame: frame(act, &commands),
        })
    }

    // Consume the earlier retry right in the same transaction as reserving the next id.
    pub(super) async fn reserve(
        &self,
        session: SessionId,
        preview: &NonEmptyText,
        expected: &NonEmptyText,
        initial: &GitActFrame,
        retry: Option<GitActRetryPoint>,
    ) -> Result<(), HandlerError> {
        let mut changes = vec![session_exists_statement(&session)];
        if let Some(point) = retry {
            changes.push(WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE session_git_actions SET retried=1
                    WHERE session_id=@session AND act_id=@act AND retried=0",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@session", session.text().as_str()),
                    text_binding("@act", point.act_id.text().as_str()),
                ]),
                expected_row_count: Some(1),
            });
        }
        changes.push(WriteStatement {
            sql: Cow::Borrowed(
                "INSERT INTO session_git_actions
                (session_id, act_id, preview_key, expected_key, progress)
                VALUES (@session, @act, @preview, @expected, @progress)
                ON CONFLICT (session_id, act_id) DO NOTHING",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@session", session.text().as_str()),
                text_binding("@act", initial.act_id.text().as_str()),
                text_binding("@preview", preview.as_str()),
                text_binding("@expected", expected.as_str()),
                text_binding(
                    "@progress",
                    &serde_json::to_string(initial.commands.as_slice()).map_err(read_failure)?,
                ),
            ]),
            expected_row_count: Some(1),
        });
        match self.writer.write(changes).await {
            Ok(_) => Ok(()),
            Err(WriteError::Refused { .. }) => {
                Err(unavailable("This Git action is no longer available."))
            }
            Err(error) => Err(read_failure(error)),
        }
    }

    pub(super) async fn save_progress(
        &self,
        session: SessionId,
        expected: &NonEmptyText,
        latest: &GitActFrame,
        outcome: Option<Settlement>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let update = WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE session_git_actions SET expected_key=@expected, progress=@progress
                WHERE session_id=@session AND act_id=@act AND retried=0",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@session", session.text().as_str()),
                text_binding("@act", latest.act_id.text().as_str()),
                text_binding("@expected", expected.as_str()),
                text_binding(
                    "@progress",
                    &serde_json::to_string(latest.commands.as_slice())?,
                ),
            ]),
            expected_row_count: Some(1),
        };
        if let Some(event) = outcome
            && event.publish(&self.appender, vec![update.clone()]).await?
        {
            return Ok(());
        }
        // Staging has no event. The checkout observer may also have published first.
        self.writer.write(vec![update]).await?;
        Ok(())
    }
}
