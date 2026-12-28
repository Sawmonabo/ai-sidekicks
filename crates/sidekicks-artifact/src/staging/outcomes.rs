//! One durable outcome per pick or resource content, ordered with the staged files.

use std::borrow::Cow;

use rusqlite::{named_params, types::Value};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::session::draft::{
    SessionAttachmentItem, SessionAttachmentRefusal, StagedSessionAttachment,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::CallOrigin;
use sidekicks_session::directory::lookups::{session_exists_statement, write_while_session_exists};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, returned_integer,
};

use super::{StagedAttachmentStore, artifact_error_of};
use crate::refusals::ArtifactError;

const EARLIER: &str = "SELECT artifact_id, refusal FROM session_staged_attachments
  WHERE session_id = @sessionId AND client_staging_id = @clientStagingId
  ORDER BY position";

// Keep all the siblings of a staged file. Bound inactive history by whole picks, not contents.
const PRUNE: &str = "DELETE FROM session_staged_attachments
  WHERE session_id = @sessionId AND client_staging_id IN (
    SELECT client_staging_id FROM session_staged_attachments
    WHERE session_id = @sessionId
    GROUP BY client_staging_id HAVING COUNT(artifact_id) = 0
    ORDER BY MAX(position) DESC LIMIT -1 OFFSET 256)";

const RESERVE: &str = "INSERT INTO session_staged_attachments
    (session_id, client_staging_id, position, staged_at, refusal)
    SELECT @sessionId, @clientStagingId, base.last + item.key + 1, @now, item.value
    FROM (SELECT COALESCE(MAX(position),0) AS last FROM session_staged_attachments
          WHERE session_id = @sessionId) AS base, json_each(@answers) AS item
    RETURNING position";

/// A replay finds both accepted and refused contents. An empty result means canceled.
#[derive(Default)]
pub struct EarlierStaging {
    /// Staged files still belonging to this pick, in server order.
    pub staged: Vec<StagedSessionAttachment>,
    /// All refusals for the pick, in server order.
    pub refused: Vec<SessionAttachmentRefusal>,
}

/// Position reserved for one content of the pick before copying starts.
#[derive(Clone, Copy)]
pub struct StagingPosition(i64);

impl StagedAttachmentStore {
    /// Release an upload made redundant by an earlier answer or a rule refusal.
    /// Only an unfinished file under the same caller and pick can be discarded.
    /// Returns a store error if the spool cannot be removed.
    pub async fn discard_upload(
        &self,
        session: SessionId,
        item: &SessionAttachmentItem,
        caller: &CallOrigin,
    ) -> Result<(), ArtifactError> {
        if let SessionAttachmentItem::Upload {
            client_staging_id,
            ingest_id,
            ..
        } = item
        {
            self.ingest
                .discard_pick(session, client_staging_id, caller, Some(ingest_id))
                .await?;
        }
        Ok(())
    }

    /// Read the earlier result without contacting the server again. Fails on a store error.
    pub async fn earlier_answer(
        &self,
        session_id: SessionId,
        client_staging_id: &ClientUuid,
    ) -> Result<Option<EarlierStaging>, ArtifactError> {
        let id = client_staging_id.clone();
        self.reads
            .read(
                ReadLength::Short,
                move |connection| -> Result<_, ArtifactError> {
                    let mut statement = connection.prepare_cached(EARLIER)?;
                    let mut rows = statement.query(named_params! {
                        "@sessionId": session_id.text().as_str(),
                        "@clientStagingId": id.as_str(),
                    })?;
                    let mut earlier = None;
                    while let Some(row) = rows.next()? {
                        let answer = earlier.get_or_insert_with(EarlierStaging::default);
                        if let Some(artifact_id) =
                            optional_text_column(row, 0, |text| ArtifactId::new(&text))?
                        {
                            answer.staged.push(StagedSessionAttachment {
                                client_staging_id: id.clone(),
                                artifact_id,
                            });
                        } else if let Some(refusal) = optional_text_column(row, 1, |text| {
                            serde_json::from_str::<SessionAttachmentRefusal>(&text)
                                .map_err(StoredJsonFault::from)
                        })? {
                            answer.refused.push(refusal);
                        }
                    }
                    Ok(earlier)
                },
            )
            .await
    }

    /// Reserve every result together. An interruption leaves a named retry for each unfinished
    /// content. Fails when the session no longer exists or the write fails.
    pub async fn reserve_pick(
        &self,
        session: SessionId,
        id: &ClientUuid,
        answers: &[SessionAttachmentRefusal],
    ) -> Result<Vec<StagingPosition>, ArtifactError> {
        self.write_pick(session, id, Some(answers)).await
    }

    /// Withdraw all results of one pending pick, including when cancellation wins before add.
    /// Returns the remaining set, or fails on a store error.
    pub async fn cancel_pick(
        &self,
        session: SessionId,
        id: &ClientUuid,
        caller: &CallOrigin,
    ) -> Result<Vec<sidekicks_contracts::session::draft::SessionAttachmentSummary>, ArtifactError>
    {
        self.write_pick(session, id, None).await?;
        self.ingest.discard_pick(session, id, caller, None).await?;
        self.staged_set(session).await
    }

    async fn write_pick(
        &self,
        session: SessionId,
        id: &ClientUuid,
        answers: Option<&[SessionAttachmentRefusal]>,
    ) -> Result<Vec<StagingPosition>, ArtifactError> {
        let session_binding = text_binding("@sessionId", session.text().as_str());
        let pick_binding = text_binding("@clientStagingId", id.as_str());
        let mut statements = vec![
            session_exists_statement(&session),
            sidekicks_store::events::session::ownership::writable_statement(session),
        ];
        if answers.is_none() {
            statements.push(WriteStatement {
                sql: Cow::Borrowed(
                    "DELETE FROM session_staged_attachments
                    WHERE session_id=@sessionId AND client_staging_id=@clientStagingId",
                ),
                bindings: StatementBindings::Named(vec![
                    session_binding.clone(),
                    pick_binding.clone(),
                ]),
                expected_row_count: None,
            });
        }
        let data = answers.map_or_else(
            || json_list_binding("@answers", &[None::<u8>]),
            |values| json_list_binding("@answers", &values),
        );
        let reserved = statements.len();
        statements.push(WriteStatement {
            sql: Cow::Borrowed(RESERVE),
            bindings: StatementBindings::Named(vec![
                session_binding.clone(),
                pick_binding,
                text_binding("@now", WireInstant::now().as_str()),
                data,
            ]),
            expected_row_count: Some(answers.map_or(1, <[SessionAttachmentRefusal]>::len)),
        });
        statements.push(WriteStatement {
            sql: Cow::Borrowed(PRUNE),
            bindings: StatementBindings::Named(vec![session_binding]),
            expected_row_count: None,
        });
        let results = self
            .writer
            .write(statements)
            .await
            .map_err(|error| match error {
                sidekicks_store::database::writer::WriteError::Refused {
                    statement_index: 0,
                    ..
                } => ArtifactError::from(sidekicks_ipc::not_found::session::session_not_found(
                    &session,
                )),
                sidekicks_store::database::writer::WriteError::Refused {
                    statement_index: 1,
                    ..
                } => sidekicks_ipc::domain_error::DomainError::new(
                    sidekicks_store::events::session::ownership::READ_ONLY,
                    sidekicks_contracts::jsonrpc::refusal::RefusalCode::SessionChangeRefused,
                )
                .into(),
                other => other.into(),
            })?;
        let mut positions = results[reserved]
            .rows
            .iter()
            .map(|row| returned_integer(row, 0))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        positions.sort_unstable();
        Ok(positions.into_iter().map(StagingPosition).collect())
    }

    /// Replace the interrupted-copy cause with the actual refusal. Fails on a store error.
    pub async fn refuse_copy(
        &self,
        session: SessionId,
        position: StagingPosition,
        answer: &SessionAttachmentRefusal,
    ) -> Result<(), ArtifactError> {
        let refusal = serde_json::to_string(answer).expect("a staging refusal writes as JSON");
        write_while_session_exists(
            &self.writer,
            &session,
            position.settle(session, &answer.client_staging_id, None, Some(&refusal)),
        )
        .await
        .map_err(artifact_error_of)?;
        Ok(())
    }
}

impl StagingPosition {
    pub(super) fn settle(
        self,
        session: SessionId,
        id: &ClientUuid,
        artifact: Option<ArtifactId>,
        refusal: Option<&str>,
    ) -> WriteStatement {
        WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE session_staged_attachments
                SET artifact_id=?4, refusal=?5
                WHERE session_id=?1 AND client_staging_id=?2 AND position=?3
                AND refusal IS NOT NULL",
            ),
            bindings: StatementBindings::Positional(vec![
                Value::Text(session.text().as_str().to_owned()),
                Value::Text(id.as_str().to_owned()),
                Value::Integer(self.0),
                Value::from(artifact.map(|file| file.text().as_str().to_owned())),
                Value::from(refusal.map(str::to_owned)),
            ]),
            expected_row_count: Some(1),
        }
    }
}
