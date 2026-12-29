//! Commit the conversation, session, workspace and provider identity as one write. A failed read
//! or workspace admission never leaves a partial session for a later import to skip.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::PathBuf;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::cloud::{CloudSession, CloudTaskUpdatedPayload, CloudWork};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::account::record::CredentialGeneration;
use sidekicks_contracts::provider::account::record::{
    ProviderAccountHealthState, ProviderAccountId,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::repo::mount::{ExecutionMode, RepoMountId};
use sidekicks_contracts::run::events::AgentRunEffortReportedPayload;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::UserMessageSentPayload;
use sidekicks_contracts::run::queued::{
    AgentRunQueuedNewState, AgentRunQueuedPayload, ChildRunProvenance, RunQueuedSessionAgentPayload,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::directory::SessionLead;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{FreeFormText, TextError};
use sidekicks_provider::account::resolver::{credential_guard, current_registered_account};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::{
    ConversationRead, ConversationSource, ImportedRow, ImportedTurn, RecordedPrompt,
};
use sidekicks_provider::driver::session_control::StartingLevel;
use sidekicks_provider::left_conversations::claim_import;
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::appender::{
    SessionEventDraft, SessionEventDraftError, SessionEventLinkage,
};

use super::provisioning::activation_events;
use super::{CreateTarget, SessionCreateError, SessionCreation, created_event};
use crate::auto_title::{first_words_of, message_first_words};
use crate::changes::session_name_of;
use crate::permission_level::SessionPermission;
use crate::run::projection::{RunStateSwap, insert_queued_run_statement, swap_run_state_statement};
use crate::run::read::safe_run_version;
use crate::run::state_change::RunStateChange;

type Append = (SessionEventDraft, SessionEventLinkage);

/// The record to copy and the project folder the new session adopts.
pub struct SessionImport {
    /// Its provider.
    pub provider: ProviderId,
    /// The provider's conversation id.
    pub provider_session_id: String,
    /// The provider store the record belongs to.
    pub source: ConversationSource,
    /// Where the original transcript was written, which can differ from the project's disk.
    pub source_place: Option<Place>,
    /// The project already attached for this import.
    pub project_id: ProjectId,
    /// Its attached folder.
    pub repo_mount_id: RepoMountId,
    /// The provider's working folder or the tree the caller created.
    pub directory: PathBuf,
    /// A supplied title takes precedence over the first message.
    pub title: Option<String>,
    /// A hosted origin whose successful pull must commit alongside the new session.
    pub cloud: Option<CloudSession>,
}

/// Why the new session could not be imported. No session or transcript was written.
#[derive(Debug, thiserror::Error)]
pub enum SessionImportError {
    /// The provider has no local conversation store.
    #[error("This provider has no local conversations")]
    NoStore,
    /// The driver no longer holds the selected source in its original place.
    #[error("The conversation folder changed. Review the import again.")]
    SourceChanged,
    /// The conversation had no transcript rows.
    #[error("The conversation is empty")]
    Empty,
    /// The selected provider account changed while the import was running.
    #[error("The provider account changed")]
    AccountChanged,
    /// An imported name did not fit the session name contract.
    #[error("The conversation name could not be read")]
    Name(#[from] TextError),
    /// The driver could not read this conversation.
    #[error(transparent)]
    Driver(#[from] DriverError),
    /// The new session could not be prepared or written.
    #[error(transparent)]
    Create(#[from] SessionCreateError),
}

type ImportScope = (
    ProviderId,
    ProviderAccountId,
    CredentialGeneration,
    bool,
    Option<Place>,
    PathBuf,
);

/// The provider's lead settings for each distinct folder and sign-in within one import.
#[derive(Default)]
pub struct ImportLeads {
    readings: HashMap<ImportScope, (SessionLead, StartingLevel)>,
}

/// The receiving session's lead identifies each historical turn.
pub struct ImportedLead<'a> {
    /// The existing or newly created session.
    pub session_id: SessionId,
    /// The lead on the selected leg.
    pub agent_id: AgentId,
    /// The account admitting the copy, or the original binding's for a return.
    /// Historical usage comes only from recorded provider events.
    pub account: &'a ProviderAccountId,
}

impl SessionCreation {
    /// Read and append a provider's saved conversation in its own folder. A duplicate provider
    /// identity, an unreadable conversation or a failed bind aborts the whole write.
    pub async fn import_conversation(
        &self,
        import: SessionImport,
        leads: &mut ImportLeads,
    ) -> Result<SessionId, SessionImportError> {
        let session_id =
            SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id");
        let key = ClientUuid::new(session_id.to_string()).expect("a session id is a UUID");
        let provider = &import.provider;
        let driver = self
            .providers
            .lookup(provider)
            .map_err(SessionCreateError::Refused)?;
        let reader = driver
            .conversation_reader()
            .ok_or(SessionImportError::NoStore)?;
        let selected = provider.clone();
        let payer = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                Ok::<_, SessionCreateError>(current_registered_account(&snapshot, &selected)?)
            })
            .await?;
        let account = &payer.account_id;
        let generation = payer.credential_generation;
        let authenticated = payer
            .health
            .as_ref()
            .is_some_and(|health| health.state == ProviderAccountHealthState::Authenticated);
        let binding = self
            .workspaces
            .bind_import(session_id, import.repo_mount_id, &import.directory)
            .await
            .map_err(SessionCreateError::Workspace)?;
        let place = self.read_project_place(import.project_id).await?;
        let folder_key = (
            provider.clone(),
            account.clone(),
            generation,
            authenticated,
            place.clone(),
            import.directory.clone(),
        );
        let (lead, starting) = match leads.readings.entry(folder_key) {
            Entry::Occupied(held) => held.into_mut(),
            Entry::Vacant(slot) => {
                let (mut lead, reading) = self
                    .read_initial_lead(
                        &payer,
                        place.clone(),
                        Some(import.directory.clone()),
                        None,
                        None,
                    )
                    .await?;
                // This is a preview for the first new turn. The imported turns made no picks.
                lead.larger_window = None;
                slot.insert((lead, StartingLevel::from_lead(reading, None)))
            }
        };
        let target = CreateTarget {
            use_provider_model: true,
            effort_toggle: None,
            key: &key,
            lead,
            permission_level: None,
            session_mode: None,
            shape: SessionShape::Project,
            project_id: Some(import.project_id),
            execution_mode: ExecutionMode::BoundRoot,
            request_head: None,
            group_id: None,
            directory: Some(import.directory.to_string_lossy().into_owned()),
        };
        let (mut session, resolved) = self.prepare_birth(target, session_id, None).await?;
        if &resolved.provider_account_id != account {
            return Err(SessionImportError::AccountChanged);
        }
        let selected_home = match &import.source {
            ConversationSource::Local { home, .. } => Some(home.clone()),
            ConversationSource::Account(_) => None,
        };
        let imported = reader
            .read_conversation(ConversationRead {
                place: import.source_place.clone(),
                session_id,
                agent_id: session.agent.agent_id,
                provider_session_id: import.provider_session_id.clone(),
                source: import.source,
            })
            .await?;
        if selected_home.is_some_and(|home| home != imported.home)
            || imported.home.place.as_ref()
                != sidekicks_workspace::wsl::distribution_place(import.source_place.as_ref())
        {
            return Err(SessionImportError::SourceChanged);
        }
        let mut turns = imported.turns;
        turns.retain(|turn| turn.parent_run_id.is_some() || !turn.rows.is_empty());
        if turns.is_empty() {
            return Err(SessionImportError::Empty);
        }
        let title = import.title.or_else(|| {
            turns
                .iter()
                .flat_map(|turn| &turn.rows)
                .find_map(|row| match row {
                    ImportedRow::Prompt(prompt) => Some(first_words_of(prompt.message.as_str())),
                    ImportedRow::Spoken(spoken, _) => spoken
                        .answer_id
                        .is_none()
                        .then(|| first_words_of(spoken.text.as_str())),
                    ImportedRow::Event(_) => None,
                })
        });
        session.name = title.as_deref().map(session_name_of).transpose()?.flatten();
        session.place = place;
        let (_, draft, mut linkage) = created_event(&session, &resolved)?;
        let permission =
            SessionPermission::starting(starting.requested_level, starting.level, authenticated);
        linkage.transactional_prelude.push(credential_guard(
            account,
            generation,
            permission.effective == PermissionLevel::Reviewed,
        ));
        linkage.transactional_prelude.push(claim_import(
            session_id,
            provider,
            import.source_place.as_ref(),
            &imported.home.path,
            &import.provider_session_id,
        ));
        let mut appends = vec![(draft, linkage), binding.append];
        appends.extend(activation_events(
            session_id,
            None,
            permission,
            starting.session_mode,
            starting.provider_warning.clone(),
        )?);
        let lead = ImportedLead {
            session_id,
            agent_id: session.agent.agent_id,
            account,
        };
        for turn in turns {
            lead.append_turn(turn, &mut appends)
                .map_err(SessionCreateError::Draft)?;
        }
        if let Some(cloud) = import.cloud {
            let source = cloud.session_id;
            let pulled = SessionEvent::CloudTaskUpdated(CloudTaskUpdatedPayload {
                task: CloudWork::Session(cloud),
                imported_session_id: Some(session_id),
                released_snapshot_id: None,
                retained_file_count: None,
            });
            appends.push((
                SessionEventDraft::of_session(source, &pulled)
                    .map_err(SessionCreateError::Draft)?,
                SessionEventLinkage::default(),
            ));
        }
        self.appender
            .append_together(appends)
            .await
            .map_err(SessionCreateError::Append)?;
        Ok(session_id)
    }
}

impl ImportedLead<'_> {
    /// Append history without starting a run, applying tools or creating a checkpoint.
    /// The caller commits all turns and their boundary in the same write.
    pub fn append_turn(
        &self,
        turn: ImportedTurn,
        appends: &mut Vec<Append>,
    ) -> Result<(), SessionEventDraftError> {
        let first = appends.len();
        self.append_history(turn, appends)?;
        for (draft, _) in &mut appends[first..] {
            draft.mark_historical();
        }
        Ok(())
    }

    fn append_history(
        &self,
        turn: ImportedTurn,
        appends: &mut Vec<Append>,
    ) -> Result<(), SessionEventDraftError> {
        let session_id = self.session_id;
        let run_id = turn.run_id;
        if turn.parent_run_id.is_none()
            && !turn.rows.is_empty()
            && turn.rows.iter().all(|row| match row {
                ImportedRow::Spoken(..) => true,
                // A terminal can finish an existing run's foreground
                // call without creating a new turn or sending a prompt.
                ImportedRow::Event(draft) => matches!(
                    draft.event_type(),
                    SessionEventType::AgentToolCallCompleted
                        | SessionEventType::AgentToolCallFailed
                ),
                ImportedRow::Prompt(_) => false,
            })
        {
            return self.append_rows(run_id, turn.rows, appends);
        }
        let queued = AgentRunQueuedPayload::SessionAgent(RunQueuedSessionAgentPayload {
            session_id,
            run_id,
            run_version: SafeInt::ZERO,
            new_state: AgentRunQueuedNewState::Value,
            agent_id: self.agent_id,
            resolved_agent: None,
            // An imported child has inspectable history, but no addressable live binding.
            provider_child: None,
            parent_run_id: turn.parent_run_id,
            reached_by: turn
                .parent_run_id
                .map(|_| ChildRunProvenance::ProviderSubagent),
            effective_run_config: None,
            admitted_model_family: None,
            admitted_provider_account_id: self.account.clone(),
        });
        let insert = insert_queued_run_statement(&queued);
        let link = || SessionEventLinkage {
            occurred_at: turn.occurred_at.clone(),
            ..SessionEventLinkage::default()
        };
        appends.push((
            SessionEventDraft::of_session(session_id, &SessionEvent::AgentRunQueued(queued))?,
            SessionEventLinkage {
                transactional_prelude: vec![insert],
                ..link()
            },
        ));
        let change = |previous_state,
                      run_version,
                      report: RunStateReport|
         -> Result<Append, SessionEventDraftError> {
            let swap = RunStateSwap {
                session_id,
                run_id,
                previous_state,
                new_state: report.entry.state(),
                run_version,
            };
            Ok((
                RunStateChange::from(report).into_draft(&swap)?,
                SessionEventLinkage {
                    transactional_prelude: vec![swap_run_state_statement(&swap)],
                    ..link()
                },
            ))
        };
        appends.push(change(
            RunState::Queued,
            1,
            RunStateReport::new(run_id, RunStateEntry::Starting),
        )?);
        let running_version = 2;
        appends.push(change(
            RunState::Starting,
            running_version,
            RunStateReport::new(
                run_id,
                RunStateEntry::Running {
                    execution_posture: None,
                },
            ),
        )?);
        if let Some(settings) = turn.launch_settings {
            let report = SessionEvent::AgentRunEffortReported(AgentRunEffortReportedPayload {
                session_id,
                run_id,
                run_version: safe_run_version(running_version),
                model_id: settings.model_id,
                effort: settings.effort,
                setting_sources: settings.setting_sources,
            });
            appends.push((SessionEventDraft::of_session(session_id, &report)?, link()));
        }
        self.append_rows(run_id, turn.rows, appends)?;
        appends.push(change(RunState::Running, 3, turn.end)?);
        Ok(())
    }

    fn append_rows(
        &self,
        run_id: RunId,
        rows: Vec<ImportedRow>,
        appends: &mut Vec<Append>,
    ) -> Result<(), SessionEventDraftError> {
        let session_id = self.session_id;
        for row in rows {
            match row {
                ImportedRow::Spoken(spoken, occurred_at) => appends.push((
                    crate::voice::spoken_message(session_id, None, spoken)?,
                    SessionEventLinkage {
                        occurred_at,
                        ..SessionEventLinkage::default()
                    },
                )),
                ImportedRow::Event(draft) => appends.push((*draft, SessionEventLinkage::default())),
                ImportedRow::Prompt(prompt) => appends.push((
                    recorded_prompt(session_id, run_id, prompt)?,
                    SessionEventLinkage::default(),
                )),
            }
        }
        Ok(())
    }
}

/// Record an imported prompt under its original owner without dispatching it.
/// Fails when the stored words or their identity break the event contract.
pub fn recorded_prompt(
    session_id: SessionId,
    run_id: RunId,
    prompt: RecordedPrompt,
) -> Result<SessionEventDraft, SessionEventDraftError> {
    let RecordedPrompt {
        digest,
        message,
        at,
    } = prompt;
    let sent = UserMessageSentPayload {
        attachments: Vec::new(),
        mentions: Vec::new(),
        file_mentions: Vec::new(),
        session_id,
        provider_prompt_digest: Some(digest),
        queue_item_id: None,
        client_idempotency_key: None,
        run_id: Some(run_id),
        actor: FreeFormText::new("person".to_owned()).expect("a short actor name"),
        device_id: None,
        first_words: message_first_words(message.as_str(), &[]),
        message,
        origin: None,
        answers_question_id: None,
        picked_labels: None,
        answer_pages: None,
        plan_message: None,
        cloud_task: None,
    };

    let mut row = SessionEventDraft::new(sent, SessionEvent::UserMessageSent)?;
    row.mark_historical();
    Ok(match at {
        Some(at) => row.with_occurred_at(at),
        None => row,
    })
}
