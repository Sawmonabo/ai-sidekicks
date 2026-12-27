//! One readable source point shared by the fork and its preview.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use rusqlite::Connection;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountHealthState,
};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::directory::SessionForkPreviewRequest;
use sidekicks_contracts::session::event_cursor::{
    EventCursor, decode_event_cursor, encode_event_cursor,
};
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::resolver::{
    active_credential_guard, check_sign_in, credential_guard, registered_provider_account,
};
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::session_control::permission_level_not_offered;
use sidekicks_provider::runtime_binding::store::{RuntimeBinding, read_newest_binding_on_provider};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::read::{
    DamagedFromSequenceReader, SessionEventReads, session_read_bound,
};
use sidekicks_workspace::git::process::{GitCall, background_read};
use sidekicks_workspace::working_folder::{SessionWorkingFolder, read_working_folder};

use super::super::destination::level_guard;
use super::{ForkError, SessionForks, refused};
use crate::checkpoints::store::Checkpoint;
use crate::checkpoints::store::kept::{
    lead_message_checkpoint_before, list_checkpoints, read_provider_message_id,
    read_provider_turn_id, turn_start_checkpoint,
};
use crate::console_state::read_session_auto_memory;
use crate::permission_level::{SessionPermission, read_session_permission_level};
use crate::run::agent::{SessionLead, lead_binding_guard, read_lead_revision};
use crate::run::conversation_anchors::ConversationRuns;
use crate::run::ids::read_agent_run_ids;
use crate::run::stored_leg::{read_lead_binding_on, runtime_payer_guard};
use crate::service::{SessionReadRecord, read_session_record_and_permission};

/// The parent's folder and the commit the new branch starts on.
pub(super) struct ProjectSource {
    pub(super) project_id: ProjectId,
    pub(super) prompt: String,
    pub(super) mount_id: RepoMountId,
    pub(super) working: SessionWorkingFolder,
}

impl ProjectSource {
    pub(super) fn folder(&self) -> &Path {
        self.working
            .working_folder
            .as_deref()
            .expect("a selected folder")
    }
}

/// The history included by the anchor and the files from beyond it that must be put back.
pub(super) struct Source {
    pub(super) session: SessionReadRecord,
    pub(super) requested_level: PermissionLevel,
    pub(super) auto_memory: Option<bool>,
    pub(super) title: String,
    pub(super) lead: SessionLead,
    pub(super) binding: RuntimeBinding,
    pub(super) owners: Arc<ConversationRuns>,
    revision: i64,
    generation: Option<CredentialGeneration>,
    pub(super) project: Option<ProjectSource>,
    pub(super) anchor: EventCursor,
    pub(super) sequence: i64,
    pub(super) message_id: QueueItemId,
    pub(super) is_user_message: bool,
    pub(super) turn_id: Option<ProviderTurnId>,
    pub(super) turn_count: SafeInt<0>,
    pub(super) opening: Checkpoint,
    pub(super) next: Option<Checkpoint>,
}

impl SessionForks {
    /// Looks up the original message, including a cloud prompt's preceding local turn.
    pub(super) async fn source(
        &self,
        request: SessionForkPreviewRequest,
    ) -> Result<Source, ForkError> {
        let damaged = Arc::clone(&self.read_damaged_from_sequence);
        let source = self
            .creation
            .reads
            .read(ReadLength::Long, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                read_source(&snapshot, &*damaged, &request)
            })
            .await?;
        self.creation.providers.check_capability(
            &source.binding.provider_name,
            DriverCapabilityFlag::SessionFork,
        )?;
        Ok(source)
    }

    /// Reconfirm the exact conversation after workspace setup. A different
    /// current account is immaterial. The original payer must still be usable.
    pub(super) async fn verify_source(
        &self,
        source: &Source,
    ) -> Result<Vec<WriteStatement>, ForkError> {
        let id = source.session.id;
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &id, None);
        let revision = source.revision;
        let generation = source.generation;
        let level = source.session.permission_level;
        // A suspended preference or a stricter caller cannot grant Reviewed.
        let reviewed = level == PermissionLevel::Reviewed && source.requested_level == level;
        let original = source.binding.clone();
        self.creation
            .reads
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let changed = || refused("Session settings changed");
                let stored =
                    read_lead_binding_on(&snapshot, &id, bound, None, true)?.ok_or_else(changed)?;
                if stored.sequence != revision
                    || stored.binding.as_ref() != Some(&original)
                    || read_session_permission_level(&snapshot, &id)? != level
                {
                    return Err(changed());
                }
                let account = &original.spawn_config.provider_account_id;
                let payer =
                    registered_provider_account(&snapshot, &original.provider_name, account)?;
                let health = payer.health.as_ref().map(|health| health.state);
                check_sign_in(health, "Sign in again to copy this session.")?;
                if generation != Some(payer.credential_generation) {
                    return Err(changed());
                }
                let credential = if reviewed {
                    let authenticated = health == Some(ProviderAccountHealthState::Authenticated);
                    if SessionPermission::starting(level, level, authenticated).effective != level {
                        return Err(permission_level_not_offered(level).into());
                    }
                    credential_guard(account, payer.credential_generation, true)
                } else {
                    active_credential_guard(account, payer.credential_generation)
                };
                Ok(vec![
                    lead_binding_guard(&id, revision, bound),
                    runtime_payer_guard(
                        &id,
                        &stored.lead,
                        bound,
                        true,
                        Some((&original.id, account)),
                    ),
                    level_guard(id, level),
                    credential,
                ])
            })
            .await
    }

    /// Reads the current commit from this session's checkout, which can itself be a linked tree.
    pub(super) async fn head(
        &self,
        source: &Source,
        project: &ProjectSource,
    ) -> Result<GitObjectId, ForkError> {
        let head = self
            .git
            .run(
                source.session.place.as_ref(),
                GitCall::read(background_read(
                    project.folder(),
                    &["rev-parse", "--verify", "HEAD"],
                )),
            )
            .await?;
        GitObjectId::new(String::from_utf8_lossy(&head.stdout).trim().to_owned())
            .ok_or_else(|| refused("Git did not return the current commit"))
    }
}

fn read_source(
    reader: &Connection,
    damaged: &DamagedFromSequenceReader,
    request: &SessionForkPreviewRequest,
) -> Result<Source, ForkError> {
    let id = request.session_id;
    let (session, permission) =
        read_session_record_and_permission(reader, &id)?.ok_or_else(|| session_not_found(&id))?;
    let events = SessionEventReads::new(reader, damaged);
    let read_bound = events.read_bound(&id, None);
    let (lead, revision) =
        read_lead_revision(reader, &id, read_bound)?.ok_or_else(|| session_not_found(&id))?;
    let runs = read_agent_run_ids(reader, &id, &lead.agent_id, read_bound)?;
    let binding =
        read_newest_binding_on_provider(reader, &runs, &lead.binding.provider_name, true)?
            .ok_or_else(|| refused("The session has no conversation to fork"))?;
    // Preview may still show the local history of an unavailable account.
    let generation = query_registered_account(reader, &binding.spawn_config.provider_account_id)?
        .filter(|account| account.provider == binding.provider_name)
        .map(|account| account.credential_generation);
    let invalid = || {
        DomainError::new(
            "The message is no longer in this session",
            RefusalCode::SessionEventCursorUnresolvable,
        )
    };
    let requested = decode_event_cursor(&request.anchor_cursor)
        .map_err(|error| invalid().with_source(error))?;
    let envelope = events
        .read_at_sequences(&id, &[requested])?
        .pop()
        .ok_or_else(invalid)?;
    let event = SessionEvent::from_envelope(&envelope)?;
    let is_user_message = matches!(event, SessionEvent::UserMessageSent(_));
    let cloud =
        matches!(event, SessionEvent::UserMessageSent(message) if message.cloud_task.is_some());
    let before = if cloud {
        envelope.sequence
    } else {
        SafeInt::new(envelope.sequence.get() + 1).ok_or_else(invalid)?
    };
    let (pressed, message_id) =
        lead_message_checkpoint_before(reader, damaged, id, before)?.ok_or_else(invalid)?;
    let pressed_sequence = pressed.checkpoint.message_sequence;
    let sequence = if cloud {
        i64::from(pressed.checkpoint.message_sequence)
    } else {
        requested
    };
    let anchor = encode_event_cursor(sequence).map_err(|error| invalid().with_source(error))?;
    let runs: HashSet<_> = runs.into_iter().collect();
    let owners = Arc::new(ConversationRuns::lead(reader, id, &binding.id, sequence)?);
    let points = list_checkpoints(reader, damaged, id)?;
    let mut turns = HashSet::new();
    let mut last = pressed.checkpoint;
    let mut next = None;
    for stored in points {
        let point = stored.checkpoint;
        if !runs.contains(&point.run_id) {
            continue;
        }
        if i64::from(point.message_sequence) <= sequence {
            if owners.contains(point.run_id) {
                turns.insert((point.run_id, point.turn_number));
                last = point;
            }
        } else if let Some(row) = events
            .read_at_sequences(&id, &[i64::from(point.message_sequence)])?
            .pop()
            && matches!(SessionEvent::from_envelope(&row)?, SessionEvent::UserMessageSent(message) if message.cloud_task.is_none())
        {
            next = Some(point);
            break;
        }
    }
    let project = match session.shape {
        SessionShape::Chat => None,
        SessionShape::Project => {
            let folder = read_working_folder(reader, &id)?;
            let missing = || {
                DomainError::new(
                    "The working folder is missing",
                    RefusalCode::SessionWorkingFolderMissing,
                )
            };
            folder.working_folder.as_ref().ok_or_else(missing)?;
            let mount = folder.repository.as_ref().ok_or_else(missing)?;
            let project_id = reader
                .prepare_cached("SELECT project_id FROM repo_mounts WHERE id = ?1")?
                .query_row([mount.repo_mount_id.text().as_str()], |row| {
                    text_column(row, 0, |value| ProjectId::new(&value))
                })?;
            let prompt = events
                .read_at_sequences(&id, &[i64::from(pressed_sequence)])?
                .pop()
                .ok_or_else(invalid)?;
            let SessionEvent::UserMessageSent(message) = SessionEvent::from_envelope(&prompt)?
            else {
                return Err(invalid().into());
            };
            Some(ProjectSource {
                project_id,
                prompt: message.message.as_str().to_owned(),
                mount_id: mount.repo_mount_id,
                working: folder,
            })
        }
    };
    let title = reader
        .prepare_cached(
            "SELECT coalesce(name, first_message_preview, 'Untitled') FROM sessions WHERE id = ?1",
        )?
        .query_row([id.text().as_str()], |row| row.get(0))?;
    Ok(Source {
        requested_level: permission.requested,
        auto_memory: read_session_auto_memory(reader, &id)?,
        title,
        turn_id: read_provider_turn_id(reader, damaged, id, &last)?,
        turn_count: SafeInt::from_usize(turns.len()),
        lead,
        binding,
        owners,
        revision,
        generation,
        anchor,
        sequence,
        message_id: read_provider_message_id(reader, message_id)?,
        is_user_message,
        session,
        // Snapshot refs use the opening position even when the selected
        // message was a steer later in that same turn.
        opening: turn_start_checkpoint(reader, id, last.run_id, last.turn_number)?
            .map_or(last, |stored| stored.checkpoint),
        next,
        project,
    })
}
