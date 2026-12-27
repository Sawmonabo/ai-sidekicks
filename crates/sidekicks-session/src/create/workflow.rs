//! The session that holds a workflow's unattended runs. Only a step that needs a provider
//! opens one, under the workflow's settings.

use std::borrow::Cow;
use std::sync::LazyLock;

use futures::future::BoxFuture;
use rusqlite::OptionalExtension as _;
use serde_json::json;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::events::{
    SessionCreatedPayload, SessionLifecycleChangePayload, SessionRenameOrigin,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{SessionShape, SessionState};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowName, WorkflowVersionId,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, place_column, text_column,
};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};
use sidekicks_workflow::engine::{
    SessionForWorkflow, WorkflowPlacement, WorkflowReservation, WorkflowSession,
};
use sidekicks_workspace::project::records::read_project_root_on;
use sidekicks_workspace::repo::errors::RepoRefusal;

use super::provisioning::{SessionFinishFailure, finish_failure};
use super::{SessionCreateError, SessionCreation};
use crate::changes::{renamed_event, session_name_of};

static OPEN_SESSION: LazyLock<String> = LazyLock::new(|| {
    let closed = <&'static str>::from(SessionState::Closed);
    let purging = <&'static str>::from(SessionState::PurgeRequested);
    format!(
        "s.id = d.session_id AND s.workflow_definition_id = d.id
           AND s.state NOT IN ('{closed}', '{purging}')"
    )
});

const VERSION: &str = "(SELECT id FROM workflow_versions
                       WHERE definition_id=d.id ORDER BY version_number DESC LIMIT 1)";

static READ_SESSION: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT s.id, s.place, d.provider, {VERSION} FROM workflow_definitions AS d
         LEFT JOIN sessions AS s ON {}
         WHERE d.id = ?1 AND d.deleted_at IS NULL",
        OPEN_SESSION.as_str()
    )
});

static CLAIM_SESSION: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE workflow_definitions AS d SET session_id = ?2
         WHERE d.id = ?1 AND d.deleted_at IS NULL AND {VERSION} = ?3 AND d.provider IS ?4
           AND EXISTS (SELECT 1 FROM sessions WHERE id = ?2 AND workflow_definition_id = ?1
                       AND state = '{provisioning}')
           AND NOT EXISTS (SELECT 1 FROM sessions AS s WHERE {})",
        OPEN_SESSION.as_str(),
        provisioning = <&'static str>::from(SessionState::Provisioning),
    )
});

impl SessionForWorkflow for SessionCreation {
    fn for_workflow(
        &self,
        definition_id: WorkflowDefinitionId,
        name: WorkflowName,
        project: Option<ProjectId>,
    ) -> BoxFuture<'_, Result<WorkflowSession<'_>, HandlerError>> {
        Box::pin(async move {
            let hold = self.workflow_sessions.acquire(definition_id).await;
            let ((open, stored, provider, version), root) = self
                .reads
                .read(ReadLength::Short, move |reader| {
                    let row = reader
                        .prepare_cached(&READ_SESSION)?
                        .query_row([definition_id.text().as_str()], |row| {
                            Ok((
                                optional_text_column(row, 0, |id| SessionId::new(&id))?,
                                place_column(row, 1)?,
                                optional_text_column::<ProviderId, _>(row, 2, closed_word)?,
                                text_column(row, 3, |id| WorkflowVersionId::new(&id))?,
                            ))
                        })
                        .optional()?
                        .ok_or_else(|| {
                            DomainError::new(
                                "The workflow no longer exists.",
                                RefusalCode::WorkflowDefinitionNotFound,
                            )
                            .with_detail(json!({ "definitionId": definition_id }))
                        })?;
                    let root = match project {
                        Some(project_id) => {
                            Some(read_project_root_on(reader, &project_id)?.ok_or_else(|| {
                                DomainError::from(RepoRefusal::ProjectNotFound { project_id })
                            })?)
                        }
                        None => None,
                    };
                    Ok::<_, SessionCreateError>((row, root))
                })
                .await?;
            let place = match (&root, open, &provider) {
                (Some(root), _, _) => root.place.clone(),
                (None, Some(_), _) => stored,
                (None, None, Some(provider)) => self.chat_place(provider).await?,
                (None, None, None) => sidekicks_workspace::wsl::native_place(),
            };
            let placement = WorkflowPlacement {
                place: place.clone(),
                mount: root.map(|root| root.repo_mount_id),
                provider: provider.clone(),
            };
            if let Some(id) = open {
                return Ok(WorkflowSession {
                    id,
                    version,
                    placement,
                    create: None,
                });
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
                    place,
                })),
            )
            .map_err(SessionCreateError::Draft)?;
            let renamed = SessionEventDraft::of_session(
                session_id,
                &renamed_event(
                    session_id,
                    session_name_of(name.as_str()).expect("a workflow name holds no NUL"),
                    None,
                    SessionRenameOrigin::Auto,
                ),
            )
            .map_err(SessionCreateError::Draft)?;
            let activated = SessionEventDraft::of_session(
                session_id,
                &SessionEvent::SessionActivated(SessionLifecycleChangePayload {
                    session_id,
                    previous_state: Some(SessionState::Provisioning),
                    new_state: SessionState::Active,
                    actor: None,
                }),
            )
            .map_err(SessionCreateError::Draft)?;
            let claim = WriteStatement {
                sql: Cow::Borrowed(CLAIM_SESSION.as_str()),
                bindings: StatementBindings::Positional(vec![
                    definition_id.to_string().into(),
                    session_id.to_string().into(),
                    version.to_string().into(),
                    provider.map(|value| value.to_string()).into(),
                ]),
                expected_row_count: Some(1),
            };
            let activation = SessionEventLinkage {
                transactional_prelude: vec![claim],
                preceding_events: vec![renamed, activated],
                ..SessionEventLinkage::default()
            };
            Ok(WorkflowSession {
                id: session_id,
                version,
                placement,
                create: Some(Box::new(WorkflowReservation {
                    created,
                    activation,
                    retire: Box::pin(async move {
                        let _held = hold;
                        self.retire_workflow_session(definition_id, session_id)
                            .await
                            .map_err(HandlerError::from)
                    }),
                })),
            })
        })
    }
}

// Provisioning is needed for the workspace and payload stores. Only the first
// accepted run can claim the session. Closing a reservation never closes a run.
impl SessionCreation {
    async fn retire_workflow_session(
        &self,
        definition_id: WorkflowDefinitionId,
        session_id: SessionId,
    ) -> Result<(), SessionCreateError> {
        let guard = WriteStatement {
            sql: Cow::Borrowed(
                "SELECT 1 FROM sessions
              WHERE id = ?1 AND workflow_definition_id = ?2 AND state = ?3
                AND NOT EXISTS (SELECT 1 FROM workflow_runs WHERE session_id = ?1)
                AND NOT EXISTS (SELECT 1 FROM runs WHERE session_id = ?1)",
            ),
            bindings: StatementBindings::Positional(vec![
                session_id.to_string().into(),
                definition_id.to_string().into(),
                <&'static str>::from(SessionState::Provisioning)
                    .to_owned()
                    .into(),
            ]),
            expected_row_count: Some(1),
        };
        let closed = SessionEventDraft::of_session(
            session_id,
            &SessionEvent::SessionClosed(SessionLifecycleChangePayload {
                session_id,
                previous_state: Some(SessionState::Provisioning),
                new_state: SessionState::Closed,
                actor: None,
            }),
        )?;
        match self
            .appender
            .append(
                closed,
                SessionEventLinkage {
                    transactional_prelude: vec![guard],
                    ..SessionEventLinkage::default()
                },
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if error.refused_statement_index() == Some(0) => Ok(()),
            Err(error) => Err(SessionCreateError::Append(error)),
        }
    }

    /// Retire only interrupted first starts. Recheck under the same definition
    /// lock because a live start might have finished since the scan.
    pub(super) async fn retire_unclaimed_workflows(
        &self,
    ) -> Result<Vec<Result<(), SessionFinishFailure>>, SessionCreateError> {
        let pending = self
            .reads
            .read(ReadLength::Short, |connection| {
                Ok::<_, SessionCreateError>(
                    connection
                        .prepare(
                            "SELECT workflow_definition_id, id FROM sessions
                  WHERE state = ?1 AND workflow_definition_id IS NOT NULL",
                        )?
                        .query_map([<&'static str>::from(SessionState::Provisioning)], |row| {
                            Ok((
                                text_column(row, 0, |id| WorkflowDefinitionId::new(&id))?,
                                text_column(row, 1, |id| SessionId::new(&id))?,
                            ))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?,
                )
            })
            .await?;
        let mut results = Vec::new();
        for (definition_id, session_id) in pending {
            let _hold = self.workflow_sessions.acquire(definition_id).await;
            results.push(
                self.retire_workflow_session(definition_id, session_id)
                    .await
                    .map_err(|error| finish_failure(session_id, error)),
            );
        }
        Ok(results)
    }
}
