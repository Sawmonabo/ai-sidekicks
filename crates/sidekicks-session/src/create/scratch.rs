//! A fresh Try it resolves the saved definition again. Only an idle lead may replace its
//! settings. Its conversation, explicit choices and the keys of earlier tries stay put.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use rusqlite::{OptionalExtension, named_params};
use sidekicks_agent::definition::run_start_resolution::ResolvedAgent;
use sidekicks_contracts::agent::definition::binding::{AgentBindingOverrides, ProviderToken};
use sidekicks_contracts::agent::definition::{AgentDefinitionId, ToolName};
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingChangeSource, AgentBindingContinuity, AgentProviderBindingChangedPayload,
    ScratchLead, mint_switch_id,
};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::FirstSendDestination;
use sidekicks_contracts::session::directory::{
    ScratchSessionFailure, SessionCreateDefinitionRequest, SessionCreateResponse,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{SessionShape, SessionState};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::runtime_binding::store::metadata::discard_closed_route;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventLinkage,
};
use sidekicks_store::events::session::read::{readable_event_sql, session_read_bound};

use super::{KeepLeadPick, SessionCreateError, SessionCreation};
use crate::agents::projection::read_agent_row;
use crate::run::agent::{FirstSendAction, first_send_guard};
use crate::run::stored_leg::{LeadBinding, read_lead_binding_on, runtime_payer_guard};

/// What a create from the person's device can do beyond starting a session.
pub struct CreationClient {
    /// Remember a new lead's pick.
    pub keep_pick: Arc<KeepLeadPick>,
    /// Only a Try it may apply new settings to a retained chat.
    pub scratch: Option<(DeviceId, Arc<dyn ScratchUpdates>)>,
}

/// The run queue grants exclusive access to an idle conversation before replacing its settings.
pub trait ScratchUpdates: Send + Sync {
    /// Release the obsolete idle process and commit the replacement under the same holds.
    /// Fails if running or pending work needs the original process or the write fails.
    fn apply_scratch(
        &self,
        change: ScratchChange,
    ) -> BoxFuture<'_, Result<SafeInt<0>, SessionCreateError>>;
}

/// A guarded binding event and its request key, ready for the idle transition.
pub struct ScratchChange {
    /// The session that owns the definition's scratch conversation.
    pub session_id: SessionId,
    /// The existing provider. A real provider change requires the normal switch controls.
    pub provider: ProviderId,
    appender: Arc<SessionEventAppender>,
    event: SessionEventDraft,
    guards: Vec<WriteStatement>,
    changes: Vec<WriteStatement>,
}

impl ScratchChange {
    /// Recheck the same controls and payer before releasing a process. No key is consumed.
    /// Refuses a changed destination or failure to verify it.
    pub async fn verify(&self, writer: &DatabaseWriter) -> Result<(), SessionCreateError> {
        match writer.write(self.guards.clone()).await {
            Ok(_) => Ok(()),
            Err(error) if error.refused_statement_index().is_some() => Err(changed()),
            Err(error) => Err(error.into()),
        }
    }

    /// Publishes the key and the new snapshot atomically, returning the revision for the send.
    /// Refuses a stale selection. Other append errors reach the caller.
    pub async fn commit(mut self) -> Result<SafeInt<0>, SessionCreateError> {
        self.guards.extend(self.changes);
        let linkage = SessionEventLinkage {
            transactional_prelude: self.guards,
            ..SessionEventLinkage::default()
        };
        match self.appender.append(self.event, linkage).await {
            Ok(receipt) => Ok(receipt.sequence),
            Err(error) if error.refused_statement_index().is_some() => Err(changed()),
            Err(error) => Err(SessionCreateError::Append(error)),
        }
    }
}

/// One typed refusal for both selection and the queue's final idle check.
pub fn scratch_refused(reason: ScratchSessionFailure) -> SessionCreateError {
    let message = match reason {
        ScratchSessionFailure::ChatArchived => {
            "Reopen the archived scratch session in Sessions to try this sidekick again."
        }
        ScratchSessionFailure::ProjectAttached => {
            "This scratch session now has a project. Close it in Sessions before trying again."
        }
        ScratchSessionFailure::ControlsChanged => {
            "Change access or mode in the scratch session before trying again."
        }
        ScratchSessionFailure::LocationChanged => {
            "This sidekick now runs in another location. Close its scratch session in Sessions to start there."
        }
        ScratchSessionFailure::ProviderMismatch => {
            "Switch the scratch session to this provider in Sessions or close it before trying again."
        }
        ScratchSessionFailure::AccountMismatch => {
            "The scratch session uses another account. Change the account or close the session before trying again."
        }
        ScratchSessionFailure::ScratchChanged => "The scratch session changed. Try again.",
        ScratchSessionFailure::ScratchBusy => {
            "The scratch session is busy. Wait for its work to finish and try again."
        }
        ScratchSessionFailure::HistoryDamaged => {
            "Repair the scratch session's history before trying again."
        }
    };
    DomainError::new(message, RefusalCode::SessionChangeRefused)
        .with_detail(serde_json::json!({ "reason": reason }))
        .into()
}

fn changed() -> SessionCreateError {
    scratch_refused(ScratchSessionFailure::ScratchChanged)
}

static OPEN_CHAT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT request.client_idempotency_key FROM sessions AS session
       JOIN session_create_requests AS request ON request.session_id = session.id
      WHERE session.scratch_for_definition_id = ?1 AND session.state NOT IN ('{}', '{}')",
        <&'static str>::from(SessionState::Closed),
        <&'static str>::from(SessionState::PurgeRequested)
    )
});

// A selection from the session controls keeps precedence across later tries. A previous
// Try it, model reroute or current-account move does not count as a person's model pick.
static SESSION_PICK: LazyLock<String> = LazyLock::new(|| {
    let source = serde_json::to_value(AgentBindingChangeSource::Selection)
        .expect("a closed word serializes");
    format!(
        "SELECT EXISTS (
        SELECT 1 FROM session_events AS change
         WHERE change.session_id = @session_id AND change.type = '{event}'
           AND json_extract(change.payload, '$.agentId') = @agent
           AND json_extract(change.payload, '$.inheritedFromParent') IS NULL
           AND json_extract(change.payload, '$.scratchLead') IS NULL
           AND json_extract(change.payload, '$.source') = '{selection}'
           AND {readable})",
        event = SessionEventType::AgentProviderBindingChanged.as_str(),
        selection = source.as_str().expect("a source is a word"),
        readable = readable_event_sql("change")
    )
});

/// The selection and payer against which a fresh Try it is resolved.
pub(super) struct OpenScratch {
    current: SessionCreateResponse,
    lead: LeadBinding,
    name: ToolName,
    selected: bool,
}

impl OpenScratch {
    /// A session selection made in the controls survives reuse. Each explicit request
    /// member takes precedence over that selection.
    pub(super) fn choices(
        &self,
        requested: Option<AgentBindingOverrides>,
    ) -> Option<AgentBindingOverrides> {
        let prior = &self.current.lead;
        if !self.selected
            || requested
                .as_ref()
                .and_then(|axes| axes.provider_name.as_ref())
                .is_some_and(|provider| provider.as_str() != prior.provider_name.as_str())
        {
            return requested;
        }
        let mut choices = requested.unwrap_or_default();
        choices.provider_name.get_or_insert_with(|| {
            ProviderToken::new(prior.provider_name.to_string()).expect("a provider id fits a token")
        });
        choices
            .model_id
            .get_or_insert_with(|| prior.model_id.clone());
        choices.effort.get_or_insert_with(|| prior.effort.clone());
        choices
            .output_speed
            .get_or_insert_with(|| prior.output_speed.clone());
        choices.options.get_or_insert_with(|| prior.options.clone());
        choices.larger_window.get_or_insert(prior.larger_window);
        choices
            .provider_account_id
            .get_or_insert_with(|| prior.provider_account_id.clone());
        Some(choices)
    }
}

impl SessionCreation {
    /// Find the retained chat and verify its current lead before consulting the provider.
    pub(super) async fn open_scratch(
        &self,
        id: AgentDefinitionId,
    ) -> Result<Option<OpenScratch>, SessionCreateError> {
        let key = self
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, SessionCreateError>(
                    reader
                        .prepare_cached(&OPEN_CHAT)?
                        .query_row([id.to_string()], |row| text_column(row, 0, ClientUuid::new))
                        .optional()?,
                )
            })
            .await?;
        let Some(key) = key else { return Ok(None) };
        let recorded = self.read_recorded(key).await?.ok_or_else(changed)?;
        self.finish_recorded(&recorded).await?;
        // Compare the applied snapshot itself. Only a replay projects subsequent provider
        // selections over it without applying the current definition.
        let current = self
            .read_create_response(recorded.session, super::record::CreationRead::Recorded)
            .await?;
        if current.state == SessionState::Archived {
            return Err(scratch_refused(ScratchSessionFailure::ChatArchived));
        }
        if current.shape != SessionShape::Chat {
            return Err(scratch_refused(ScratchSessionFailure::ProjectAttached));
        }
        if current.state != SessionState::Active || current.pending_switch_id.is_some() {
            return Err(changed());
        }
        let session_id = current.session_id;
        self.reads
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let bound = session_read_bound(|_| None, &session_id, None);
                let lead = read_lead_binding_on(&snapshot, &session_id, bound, None, true)?
                    .ok_or_else(changed)?;
                let row = read_agent_row(&snapshot, &current.agent_id)?.ok_or_else(changed)?;
                if lead.sequence != i64::from(current.lead_sequence)
                    || row.session_id != session_id
                    || row.binding != current.lead
                    || row.pending_switch.is_some()
                {
                    return Err(changed());
                }
                let selected = snapshot.prepare_cached(&SESSION_PICK)?.query_row(
                    named_params! {
                        "@session_id": session_id.text().as_str(),
                        "@agent": current.agent_id.text().as_str(),
                        "@read_bound": bound,
                    },
                    |row| row.get(0),
                )?;
                Ok(Some(OpenScratch {
                    current,
                    lead,
                    name: row.name,
                    selected,
                }))
            })
            .await
    }

    /// Associate the key with this chat, applying a changed snapshot only at idle.
    pub(super) async fn reuse_scratch(
        &self,
        request: &SessionCreateDefinitionRequest,
        client: Option<&CreationClient>,
        chat: OpenScratch,
        resolved: ResolvedAgent,
    ) -> Result<SessionCreateResponse, SessionCreateError> {
        let OpenScratch {
            mut current,
            lead,
            name,
            ..
        } = chat;
        let session_id = current.session_id;
        if request
            .permission_level
            .is_some_and(|wanted| wanted != current.permission_level)
            || request
                .session_mode
                .is_some_and(|mode| mode != current.session_mode)
        {
            return Err(scratch_refused(ScratchSessionFailure::ControlsChanged));
        }
        let agent = resolved.agent;
        let account = self.lead_account(&agent).await?;
        let configuration = agent.resolved_configuration.ok_or_else(changed)?;
        if resolved.place.is_some() && resolved.place != current.place {
            return Err(scratch_refused(ScratchSessionFailure::LocationChanged));
        }
        if agent.binding.provider_name != current.lead.provider_name {
            return Err(scratch_refused(ScratchSessionFailure::ProviderMismatch));
        }
        let leg = lead
            .binding
            .as_ref()
            .map(|leg| (&leg.id, &leg.spawn_config.provider_account_id));
        if leg.is_some_and(|(_, payer)| *payer != account.provider_account_id)
            || current
                .lead
                .provider_account_id
                .as_ref()
                .is_some_and(|pin| *pin != account.provider_account_id)
        {
            return Err(scratch_refused(ScratchSessionFailure::AccountMismatch));
        }
        let destination = FirstSendDestination {
            lead_sequence: current.lead_sequence,
            pending_switch_id: None,
            permission_level: Some(current.permission_level),
            session_mode: Some(current.session_mode),
        };
        let bound = session_read_bound(|_| None, &session_id, None);
        let mut guards = vec![
            first_send_guard(&session_id, &destination, FirstSendAction::Enqueue),
            runtime_payer_guard(&session_id, &lead.lead, bound, true, leg),
            account.guard,
        ];
        let record_key = WriteStatement {
            sql: Cow::Borrowed(
                "INSERT INTO scratch_session_keys(client_idempotency_key, session_id)
                 SELECT ?1, id FROM sessions WHERE id = ?2 AND scratch_for_definition_id = ?3
                    AND NOT EXISTS (SELECT 1 FROM session_create_requests
                                     WHERE client_idempotency_key = ?1)
                 ON CONFLICT(client_idempotency_key) DO NOTHING",
            ),
            bindings: StatementBindings::Positional(vec![
                request.client_idempotency_key.as_str().to_owned().into(),
                session_id.to_string().into(),
                request.lead_definition_id.to_string().into(),
            ]),
            expected_row_count: Some(1),
        };
        if name == agent.name
            && current.lead == agent.binding
            && current.resolved_configuration.as_ref() == Some(&configuration)
        {
            guards.push(record_key);
            return match self.writer.write(guards).await {
                Ok(_) => Ok(current),
                Err(error) if error.refused_statement_index().is_some() => Err(changed()),
                Err(error) => Err(error.into()),
            };
        }
        let (device, updates) = client
            .and_then(|caller| caller.scratch.as_ref())
            .ok_or_else(changed)?;
        let event = SessionEvent::AgentProviderBindingChanged(AgentProviderBindingChangedPayload {
            actor: device.clone(),
            agent_id: current.agent_id,
            session_id,
            switch_id: mint_switch_id(),
            source: AgentBindingChangeSource::Selection,
            inherited_from_parent: None,
            declared_losses: Vec::new(),
            continuity: AgentBindingContinuity::InPlace,
            from: current.lead,
            to: agent.binding.clone(),
            landed_provider_account_id: account.provider_account_id,
            previous_landed_provider_account_id: None,
            hand_over_brief_bytes: None,
            scratch_lead: Some(Box::new(ScratchLead {
                name: agent.name,
                resolved_configuration: configuration.clone(),
            })),
        });
        let mut changes = vec![record_key];
        changes.extend(lead.binding.as_ref().map(discard_closed_route));
        current.lead_sequence = updates
            .apply_scratch(ScratchChange {
                session_id,
                provider: agent.binding.provider_name.clone(),
                appender: Arc::clone(&self.appender),
                event: SessionEventDraft::of_session(session_id, &event)?,
                guards,
                changes,
            })
            .await?;
        current.lead = agent.binding;
        current.resolved_configuration = Some(configuration);
        Ok(current)
    }
}
