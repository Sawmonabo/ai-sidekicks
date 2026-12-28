//! A retry uses the original draft choices to finish provisioning and reads back the live controls.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::directory::{
    SessionBinding, SessionCreateRequest, SessionCreateResponse,
};
use sidekicks_contracts::session::groups::SessionGroupId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::id::{ClientUuid, UuidText};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_provider::account::resolver::select_current_account;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_value, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::events::session::read::session_read_bound;

use crate::agents::projection::read_agent_row;
use crate::create::provisioning::SessionToFinish;
use crate::create::{NewSession, ResolvedAccount, SessionCreateError, SessionCreation};
use crate::run::agent::{LeadModelOrigin, lead_model_origin, read_lead_revision};
use crate::run::stored_leg::read_lead_binding_on;
use crate::service::read_session_record;

/// Stores the request in the same transaction as the session's first event.
const RECORD_CREATE_REQUEST_SQL: &str = "INSERT INTO session_create_requests
  (client_idempotency_key, session_id, project_id, execution_mode, group_id, provider_account_id,
   directory, directory_required, provider_model_pending, permission_level, session_mode,
   request_head)
  VALUES (@key, @sessionId, @projectId, @executionMode, @groupId, @providerAccountId,
          @directory, @directoryRequired, @providerModelPending, @permissionLevel, @sessionMode,
          @requestHead)";

// A create's record joined with the session it made as it reads now, the lead it was born on, the
// account the record keeps it was born on and where in the mount it works.
// Activation resolves the current payer again when this binding has no pin.
static SELECT_RECORDED_CREATE_SQL: LazyLock<String> = LazyLock::new(|| {
    let session_created = SessionEventType::SessionCreated.as_str();
    format!(
        "SELECT request.session_id, request.project_id, request.execution_mode, request.group_id,
        session.state, request.permission_level, request.session_mode,
        json_extract(created.payload, '$.mainAgent.binding'),
        json_extract(created.payload, '$.mainAgent.agentId'),
        request.provider_account_id, request.directory, request.directory_required,
        session.scratch_for_definition_id IS NOT NULL, request.request_head
   FROM session_create_requests AS request
   JOIN sessions AS session ON session.id = request.session_id
   JOIN session_events AS created
     ON created.session_id = request.session_id AND created.type = '{session_created}'
  WHERE request.session_id = coalesce(
        (SELECT session_id FROM session_create_requests WHERE client_idempotency_key = @key),
        (SELECT session_id FROM scratch_session_keys WHERE client_idempotency_key = @key))"
    )
});

/// The original create and the session's state at the time of the read.
pub(crate) struct RecordedCreate {
    /// The lead, location and draft choices needed to finish provisioning.
    pub(crate) session: SessionToFinish,
    /// Only a provisioning session may still need to be bound.
    pub(super) state: SessionState,
    replay: CreationRead,
}

impl RecordedCreate {
    /// A retry can recover the earlier choices, but cannot substitute a reviewed checkout.
    pub(super) fn check_request_head(
        &self,
        request: &SessionCreateRequest,
    ) -> Result<(), DomainError> {
        let binding = match request {
            SessionCreateRequest::Chat(_) => None,
            SessionCreateRequest::Project(project) => Some(&project.binding),
            SessionCreateRequest::Definition(definition) => match &definition.binding {
                SessionBinding::Project(project) => Some(project),
                SessionBinding::Chat(_) => None,
            },
        };
        let expected = binding.and_then(|project| project.request_head.as_deref());
        let recorded = &self.session;
        if expected != recorded.request_head.as_deref()
            || binding.is_some_and(|project| {
                expected.is_some()
                    && (Some(project.project_id) != recorded.project_id
                        || project.execution_mode != recorded.execution_mode)
            })
        {
            return Err(DomainError::new(
                "The original session used a different checkout",
                RefusalCode::GitActionUnavailable,
            ));
        }
        Ok(())
    }
}

/// A scratch replay answers with the current selection over the last applied settings.
pub(super) enum CreationRead {
    /// The first response to a new session.
    New,
    /// The applied settings, without projecting subsequent selections.
    Recorded,
    /// A recorded scratch key, reflecting the actual lead and payer.
    ScratchReplay,
}

impl SessionCreation {
    /// The create `key` recorded, joined with the session it made; `None` before one landed.
    pub(crate) async fn read_recorded(
        &self,
        key: ClientUuid,
    ) -> Result<Option<RecordedCreate>, SessionCreateError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                read_recorded_create(connection, &key)
            })
            .await
    }

    /// Waits for the original press to settle and reads its result without issuing another create.
    /// Returns no session for an absent key. Fails if the stored data is unreadable.
    pub async fn read_creation(
        &self,
        key: ClientUuid,
    ) -> Result<Option<SessionCreateResponse>, SessionCreateError> {
        let _held = self.key_lock.acquire(key.clone()).await;
        let Some(recorded) = self.read_recorded(key).await? else {
            return Ok(None);
        };
        self.read_create_response(recorded.session, recorded.replay)
            .await
            .map(Some)
    }

    /// Completes an interrupted create, then reports the controls the first send will use.
    pub(super) async fn answer_recorded(
        &self,
        recorded: RecordedCreate,
    ) -> Result<SessionCreateResponse, SessionCreateError> {
        self.finish_recorded(&recorded).await?;
        self.read_create_response(recorded.session, recorded.replay)
            .await
    }

    /// Finish provisioning under the held create key before working with an earlier chat.
    pub(super) async fn finish_recorded(
        &self,
        recorded: &RecordedCreate,
    ) -> Result<(), SessionCreateError> {
        if recorded.state == SessionState::Provisioning {
            self.finish(&recorded.session).await?;
        }
        Ok(())
    }

    /// Reads the lead and the controls from the same session snapshot.
    pub(super) async fn read_create_response(
        &self,
        session: SessionToFinish,
        kind: CreationRead,
    ) -> Result<SessionCreateResponse, SessionCreateError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                let session_id = session.session_id;
                let snapshot = reader.unchecked_transaction()?;
                let current = read_session_record(&snapshot, &session_id)?
                    .ok_or_else(|| session_not_found(&session_id))?;
                let bound = session_read_bound(|_| None, &session_id, None);
                let (lead, sequence, conversation) = if matches!(kind, CreationRead::ScratchReplay)
                {
                    let source = read_lead_binding_on(&snapshot, &session_id, bound, None, true)?
                        .ok_or_else(|| session_not_found(&session_id))?;
                    (source.lead, source.sequence, source.binding)
                } else {
                    let (lead, sequence) = read_lead_revision(&snapshot, &session_id, bound)?
                        .ok_or_else(|| session_not_found(&session_id))?;
                    (lead, sequence, None)
                };
                let lead_sequence = u64::try_from(sequence)
                    .ok()
                    .and_then(SafeInt::new)
                    .ok_or(rusqlite::Error::IntegralValueOutOfRange(2, sequence))?;
                let use_provider_model =
                    match lead_model_origin(&snapshot, &session_id, &lead.agent_id)? {
                        Some(LeadModelOrigin::Preview | LeadModelOrigin::Provider) => {
                            Some(True::default())
                        }
                        Some(LeadModelOrigin::Selected) => None,
                        None => return Err(rusqlite::Error::QueryReturnedNoRows.into()),
                    };
                let mut agent = read_agent_row(&snapshot, &lead.agent_id)?
                    .filter(|agent| agent.session_id == session_id)
                    .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                // A retry reports the landed selection without changing the stored snapshot.
                // A pending switch still belongs to its own request and cannot pass firstSend.
                if matches!(kind, CreationRead::ScratchReplay)
                    && let Some(saved) = &mut agent.resolved_configuration
                {
                    let mut binding = lead.binding.clone();
                    if let Some(leg) = conversation {
                        binding.provider_account_id = Some(leg.spawn_config.provider_account_id);
                    } else if binding.provider_account_id.is_none()
                        && let CurrentProviderAccount::Current(account) =
                            select_current_account(&snapshot, &binding.provider_name)?
                    {
                        binding.provider_account_id = Some(account);
                    }
                    saved.resolved_binding = binding;
                }
                snapshot.commit()?;
                Ok::<_, SessionCreateError>(SessionCreateResponse {
                    session_id,
                    shape: current.shape,
                    state: current.state,
                    place: current.place,
                    agent_id: lead.agent_id,
                    execution_mode: session.execution_mode,
                    is_replay: !matches!(kind, CreationRead::New),
                    lead: lead.binding,
                    lead_sequence,
                    pending_switch_id: agent.pending_switch.map(|pending| pending.switch.switch_id),
                    use_provider_model,
                    resolved_configuration: agent.resolved_configuration,
                    permission_level: current.permission_level,
                    session_mode: current.session_mode,
                })
            })
            .await
    }
}

/// Keep the original choices, including a reviewed commit, through a restart or lost answer.
pub(super) fn record_create_request(
    new_session: &NewSession<'_>,
    account: &ResolvedAccount,
) -> WriteStatement {
    let session_id = new_session.session_id;
    let target = &new_session.target;
    let project_text = target.project_id.map(|id| id.text());
    let group_text = target.group_id.map(|id| id.text());
    WriteStatement {
        sql: Cow::Borrowed(RECORD_CREATE_REQUEST_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@key", target.key.as_str()),
            text_binding("@sessionId", session_id.text().as_str()),
            nullable_text_binding("@projectId", project_text.as_ref().map(UuidText::as_str)),
            (
                "@requestHead".into(),
                target.request_head.map_or(Value::Null, json_list_value),
            ),
            text_binding("@executionMode", target.execution_mode.into()),
            nullable_text_binding("@groupId", group_text.as_ref().map(UuidText::as_str)),
            text_binding("@providerAccountId", account.provider_account_id.as_str()),
            (
                Cow::Borrowed("@providerModelPending"),
                if target.use_provider_model {
                    Value::Integer(1)
                } else {
                    Value::Null
                },
            ),
            nullable_text_binding("@directory", target.directory.as_deref()),
            (
                Cow::Borrowed("@directoryRequired"),
                Value::Integer(i64::from(
                    new_session.repair.is_some() && target.directory.is_some(),
                )),
            ),
            nullable_text_binding(
                "@permissionLevel",
                target.permission_level.map(<&'static str>::from),
            ),
            nullable_text_binding(
                "@sessionMode",
                target.session_mode.map(<&'static str>::from),
            ),
        ]),
        expected_row_count: None,
    }
}

fn read_recorded_create(
    connection: &Connection,
    key: &ClientUuid,
) -> Result<Option<RecordedCreate>, SessionCreateError> {
    Ok(connection
        .prepare_cached(&SELECT_RECORDED_CREATE_SQL)?
        .query_row(named_params! { "@key": key.as_str() }, |row| {
            Ok(RecordedCreate {
                session: SessionToFinish {
                    session_id: text_column(row, 0, |text| SessionId::new(&text))?,
                    project_id: optional_text_column(row, 1, |text| ProjectId::new(&text))?,
                    execution_mode: text_column(row, 2, closed_word)?,
                    group_id: optional_text_column(row, 3, |text| SessionGroupId::new(&text))?,
                    permission_level: optional_text_column(row, 5, closed_word)?,
                    session_mode: optional_text_column(row, 6, closed_word)?,
                    agent_id: text_column(row, 8, |text| AgentId::new(&text))?,
                    lead: text_column(row, 7, |text| {
                        serde_json::from_str::<AgentProviderBinding>(&text)
                    })?,
                    provider_account_id: text_column(row, 9, closed_word::<ProviderAccountId>)?,
                    directory: optional_text_column(row, 10, FilesystemPath::new)?,
                    directory_required: row.get(11)?,
                    request_head: optional_text_column(row, 13, |text| {
                        serde_json::from_str(&text)
                    })?,
                },
                state: text_column(row, 4, closed_word)?,
                replay: if row.get(12)? {
                    CreationRead::ScratchReplay
                } else {
                    CreationRead::Recorded
                },
            })
        })
        .optional()?)
}
