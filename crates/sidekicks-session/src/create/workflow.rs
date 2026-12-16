//! The session that holds a workflow's unattended runs. Only a step that needs a provider
//! opens one, under the workflow's settings.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::OptionalExtension as _;
use serde_json::json;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::events::{
    SessionCreatedPayload, SessionLifecycleChangePayload, SessionRenameOrigin,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{SessionShape, SessionState};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::workflow::definition::document::{WorkflowDefinitionId, WorkflowName};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::optional_text_column;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};

use super::{SessionCreateError, SessionCreation};
use crate::changes::{renamed_event, session_name_of};

static OPEN_SESSION: LazyLock<String> = LazyLock::new(|| {
    let closed = <&'static str>::from(SessionState::Closed);
    let purging = <&'static str>::from(SessionState::PurgeRequested);
    format!(
        "SELECT s.id FROM workflow_definitions AS d LEFT JOIN sessions AS s
            ON s.id = d.session_id AND s.workflow_definition_id = d.id
           AND s.state NOT IN ('{closed}', '{purging}')
          WHERE d.id = ?1 AND d.deleted_at IS NULL"
    )
});

static CLAIM_SESSION: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE workflow_definitions SET session_id = ?2
           WHERE id = ?1 AND deleted_at IS NULL AND ({}) IS NULL",
        OPEN_SESSION.as_str()
    )
});

impl SessionCreation {
    /// Returns the workflow's open session. Its first run creates and names the session in
    /// the same write that attaches it to the live definition. Fails if that definition is gone.
    pub async fn for_workflow(
        &self,
        definition_id: WorkflowDefinitionId,
        name: WorkflowName,
    ) -> Result<SessionId, SessionCreateError> {
        let _held = self.workflow_sessions.acquire(definition_id).await;
        loop {
            let open = self
                .reads
                .read(ReadLength::Short, move |reader| {
                    reader
                        .prepare_cached(&OPEN_SESSION)?
                        .query_row([definition_id.text().as_str()], |row| {
                            optional_text_column(row, 0, |id| SessionId::new(&id))
                        })
                        .optional()?
                        .ok_or_else(|| {
                            SessionCreateError::from(
                                DomainError::new(
                                    "The workflow no longer exists.",
                                    RefusalCode::WorkflowDefinitionNotFound,
                                )
                                .with_detail(json!({ "definitionId": definition_id })),
                            )
                        })
                })
                .await?;
            if let Some(session_id) = open {
                return Ok(session_id);
            }
            let session_id =
                SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id");
            let created = SessionEventDraft::of_session(
                session_id,
                &SessionEvent::SessionCreated(Box::new(SessionCreatedPayload {
                    session_id,
                    shape: SessionShape::Chat,
                    main_agent: None,
                    workflow_definition_id: Some(definition_id),
                    parent: None,
                    scratch_for_definition_id: None,
                    actor: None,
                    place: None,
                })),
            )?;
            let renamed = SessionEventDraft::of_session(
                session_id,
                &renamed_event(
                    session_id,
                    session_name_of(name.as_str()).expect("a workflow name holds no NUL"),
                    None,
                    SessionRenameOrigin::Auto,
                ),
            )?;
            let activated = SessionEventDraft::of_session(
                session_id,
                &SessionEvent::SessionActivated(SessionLifecycleChangePayload {
                    session_id,
                    previous_state: Some(SessionState::Provisioning),
                    new_state: SessionState::Active,
                    actor: None,
                }),
            )?;
            let claim = WriteStatement {
                sql: Cow::Borrowed(CLAIM_SESSION.as_str()),
                bindings: StatementBindings::Positional(vec![
                    definition_id.to_string().into(),
                    session_id.to_string().into(),
                ]),
                expected_row_count: Some(1),
            };
            match self
                .appender
                .append(
                    activated,
                    SessionEventLinkage {
                        transactional_prelude: vec![claim],
                        preceding_events: vec![created, renamed],
                        ..SessionEventLinkage::default()
                    },
                )
                .await
            {
                Ok(_) => return Ok(session_id),
                // A concurrent claim or deletion rolled back this entire birth. Read the winner.
                Err(error) if error.refused_statement_index() == Some(0) => {}
                Err(error) => return Err(SessionCreateError::Append(error)),
            }
        }
    }
}
