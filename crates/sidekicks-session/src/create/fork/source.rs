//! One readable source point shared by the fork and its preview.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountHealthState,
};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::directory::SessionForkPreviewRequest;
use sidekicks_contracts::session::event_cursor::{
    EventCursor, decode_event_cursor, encode_event_cursor,
};
use sidekicks_contracts::session::id::SessionId;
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
use sidekicks_provider::runtime_binding::store::{
    RuntimeBinding, read_binding, read_newest_binding_on_provider,
};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::read::{
    DamagedFromSequenceReader, SessionEventReads, readable_event_sql, session_read_bound,
};
use sidekicks_workspace::git::process::{GitCall, background_read};
use sidekicks_workspace::working_folder::{SessionWorkingFolder, read_working_folder};

use super::super::destination::level_guard;
use super::{ForkError, SessionForks, refused};
use crate::checkpoints::store::Checkpoint;
use crate::checkpoints::store::kept::{
    fork_checkpoint_before, fork_checkpoint_guard, fork_checkpoints,
    lead_message_checkpoint_before, read_provider_message_id, read_provider_turn_id,
    turn_start_checkpoint,
};
use crate::console_state::read_session_auto_memory;
use crate::permission_level::{SessionPermission, read_session_permission_level};
use crate::run::agent::{SessionLead, lead_binding_guard, read_lead_revision};
use crate::run::conversation_anchors::{ConversationAnchorsReadError, ConversationRuns};
use crate::run::ids::read_agent_run_ids;
use crate::run::read::read_run_provider;
use crate::run::stored_leg::{BindingMatch, read_lead_binding_on, selected_binding_guard};
use crate::service::{SessionReadRecord, read_session_record_and_permission};
use crate::transcript::turn_attribution::{RunTurnReads, SessionTurnAttribution};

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

#[derive(Clone, Copy, PartialEq, Eq)]
struct Selection {
    // The parent's standing settings and the settings belonging to this conversation.
    current: i64,
    revision: i64,
    before: i64,
    queued: i64,
}

struct Conversation {
    lead: SessionLead,
    binding: RuntimeBinding,
    owners: ConversationRuns,
    selection: Selection,
    runs: HashSet<RunId>,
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
    selection: Selection,
    pub(super) pressed: Checkpoint,
    generation: Option<CredentialGeneration>,
    pub(super) project: Option<ProjectSource>,
    pub(super) anchor: EventCursor,
    pub(super) sequence: i64,
    pub(super) message_id: String,
    before: SafeInt<0>,
    reply: bool,
    pub(super) is_user_message: bool,
    pub(super) turn_id: Option<ProviderTurnId>,
    pub(super) turn_count: SafeInt<0>,
    pub(super) opening: Checkpoint,
    pub(super) next: Option<Checkpoint>,
}

impl Source {
    /// The run that took a message can have been queued after it was sent.
    pub(super) fn late_queue(&self) -> Option<i64> {
        (self.selection.queued > self.sequence).then_some(self.selection.queued)
    }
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
        let selection = source.selection;
        let pressed = source.pressed.clone();
        let before = source.before;
        let reply = source.reply;
        let generation = source.generation;
        let level = source.session.permission_level;
        // A suspended preference or a stricter caller cannot grant Reviewed.
        let reviewed = level == PermissionLevel::Reviewed && source.requested_level == level;
        let original = source.binding.clone();
        self.creation
            .reads
            .read(ReadLength::Long, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let changed = || refused("Session settings changed");
                let kept = fork_checkpoint_before(
                    &snapshot,
                    id,
                    before,
                    bound,
                    reply.then_some(&pressed.checkpoint_id),
                )?
                .ok_or_else(changed)?
                .0
                .checkpoint;
                let stored = read_conversation(&snapshot, id, bound, &kept)?;
                if kept != pressed
                    || stored.selection != selection
                    || stored.binding != original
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
                let mut guards = vec![
                    lead_binding_guard(&id, selection.current, bound),
                    selected_binding_guard(
                        &id,
                        &stored.lead,
                        bound,
                        &original,
                        BindingMatch::Revision,
                    ),
                    fork_checkpoint_guard(&pressed, before, bound, reply),
                    level_guard(id, level),
                    credential,
                ];
                if selection.revision != selection.current {
                    guards.push(lead_binding_guard(
                        &id,
                        selection.revision,
                        selection.before,
                    ));
                }
                Ok(guards)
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
        matches!(&event, SessionEvent::UserMessageSent(message) if message.cloud_task.is_some());
    let before = if cloud {
        envelope.sequence
    } else {
        SafeInt::new(envelope.sequence.get() + 1).ok_or_else(invalid)?
    };
    let points = fork_checkpoints(reader, damaged, id)?;
    // A reply can belong to a hand-over turn with no new user prompt, or
    // precede the admission of a waiting prompt already in the transcript.
    let reply = if matches!(event, SessionEvent::AgentMessageSent(_)) {
        let stamp = SessionTurnAttribution::new(id)
            .attribute(&RunTurnReads::new(reader, damaged), &envelope)
            .map_err(ConversationAnchorsReadError::from)?
            .ok_or_else(invalid)?
            .stamp;
        let point = points
            .iter()
            .map(|stored| &stored.checkpoint)
            .find(|point| {
                point.run_id == stamp.run_id
                    && point.turn.epoch == stamp.epoch
                    && point.turn.position == stamp.position
                    && !point.is_bring_back()
            })
            .ok_or_else(invalid)?;
        Some(&point.checkpoint_id)
    } else {
        None
    };
    let (stored, message_id) =
        fork_checkpoint_before(reader, id, before, read_bound, reply)?.ok_or_else(invalid)?;
    let reply = reply.is_some();
    let pressed = stored.checkpoint;
    let pressed_sequence = i64::from(pressed.message_sequence);
    if is_user_message && !cloud && pressed_sequence != requested {
        return Err(invalid().into());
    }
    let sequence = if cloud { pressed_sequence } else { requested };
    let anchor = encode_event_cursor(sequence).map_err(|error| invalid().with_source(error))?;
    let Conversation {
        lead,
        binding,
        owners,
        selection,
        runs,
    } = read_conversation(reader, id, read_bound, &pressed)?;
    // Preview may still show the local history of an unavailable account.
    let generation = query_registered_account(reader, &binding.spawn_config.provider_account_id)?
        .filter(|account| account.provider == binding.provider_name)
        .map(|account| account.credential_generation);
    let mut turns = HashSet::new();
    let mut next = None;
    for stored in points {
        let point = stored.checkpoint;
        if !runs.contains(&point.run_id) || point.is_bring_back() {
            continue;
        }
        if i64::from(point.message_sequence) <= sequence {
            if owners.contains(point.run_id) {
                turns.insert((point.run_id, point.turn_number));
            }
        } else if let Some(row) = events
            .read_at_sequences(&id, &[i64::from(point.message_sequence)])?
            .pop()
            && let SessionEvent::UserMessageSent(message) = SessionEvent::from_envelope(&row)?
            && message.cloud_task.is_none()
        {
            next = Some(point);
            break;
        }
    }
    let turn_id = read_provider_turn_id(reader, damaged, id, &pressed)?;
    // A reply can follow a steer. A provider that remaps prompts needs the
    // physical opener of this exact turn, never the last steer as a fallback.
    let start = turn_start_checkpoint(reader, id, pressed.run_id, pressed.turn_number)?
        .ok_or_else(invalid)?;
    let opening = start.checkpoint;
    let row = events
        .read_at_sequences(&id, &[i64::from(opening.message_sequence)])?
        .pop()
        .ok_or_else(invalid)?;
    let item = if reply {
        if let SessionEvent::UserMessageSent(sent) = SessionEvent::from_envelope(&row)? {
            sent.queue_item_id
        } else {
            start.turn_opening_id
        }
    } else {
        message_id
    };
    let message_id = if let Some(item) = item {
        read_provider_message_id(reader, item)?.to_string()
    } else if reply && let Some(turn) = &turn_id {
        turn.as_str().to_owned()
    } else {
        return Err(invalid().into());
    };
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
            let prompt_sequence = if reply {
                let (local, _) = lead_message_checkpoint_before(reader, damaged, id, before)?
                    .ok_or_else(invalid)?;
                i64::from(local.checkpoint.message_sequence)
            } else {
                pressed_sequence
            };
            let prompt = events
                .read_at_sequences(&id, &[prompt_sequence])?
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
        turn_id,
        turn_count: SafeInt::from_usize(turns.len()),
        lead,
        binding,
        owners: Arc::new(owners),
        selection,
        pressed,
        generation,
        anchor,
        sequence,
        message_id,
        before,
        reply,
        is_user_message,
        session,
        // Snapshot refs use the opening position even when the selected
        // message was a steer later in that same turn.
        opening,
        next,
        project,
    })
}

// A waiting message can move into a later run. Its first Running event follows
// opening and the settlement of any hand-over accepted with that prompt.
fn read_conversation(
    reader: &Connection,
    id: SessionId,
    bound: i64,
    pressed: &Checkpoint,
) -> Result<Conversation, ForkError> {
    static OPENING: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT queued.sequence, queued.correlation_id,
             (SELECT min(opened.sequence) FROM session_events opened
               WHERE opened.session_id = @session AND opened.run_id = @run
                 AND opened.type = @running AND {}
                 AND json_extract(opened.payload, '$.previousState') = @starting)
           FROM session_events queued
          WHERE queued.session_id = @session AND queued.run_id = @run
            AND queued.type = @queued AND {}",
            readable_event_sql("opened"),
            readable_event_sql("queued"),
        )
    });
    let missing = || refused("The session has no conversation to fork");
    let run = pressed.run_id;
    let (queued, copied, opened): (i64, Option<String>, Option<i64>) = reader
        .prepare_cached(&OPENING)?
        .query_row(
            named_params! {
                "@session": id.text().as_str(),
                "@run": run.text().as_str(),
                "@read_bound": bound,
                "@queued": SessionEventType::AgentRunQueued.as_str(),
                "@running": SessionEventType::AgentRunRunning.as_str(),
                "@starting": <&'static str>::from(RunState::Starting),
            },
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
        .ok_or_else(missing)?;
    let current = read_lead_binding_on(reader, &id, bound, None, true)?
        .ok_or_else(|| session_not_found(&id))?;
    let runs: HashSet<_> = read_agent_run_ids(reader, &id, &current.lead.agent_id, bound)?
        .into_iter()
        .collect();
    if !runs.contains(&run) {
        return Err(missing());
    }
    // A copied run can have no runtime binding of its own. Only the operation
    // recorded at the copy's birth can associate it with a new conversation.
    let owner = match read_run_provider(reader, &run)? {
        Some(direct) => direct.binding_id,
        None => copied.and_then(RuntimeBindingId::new).ok_or_else(missing)?,
    };
    let first = read_binding(reader, &owner)?.ok_or_else(missing)?;
    if !runs.contains(&first.run_id) {
        return Err(missing());
    }
    let owners = ConversationRuns::lead(reader, id, &owner, bound - 1)?;
    if !owners.contains(run) {
        return Err(missing());
    }
    let (lead, binding, revision, before) = if let Some(active) = current.binding
        && active.provider_name == first.provider_name
        && owners.contains(active.run_id)
    {
        (current.lead, active, current.sequence, bound)
    } else {
        // A fresh hand-over may be on the same provider. Follow relaunches
        // and payer moves within the selected conversation alone.
        let branch: Vec<_> = runs
            .iter()
            .copied()
            .filter(|run| owners.contains(*run))
            .collect();
        let binding = read_newest_binding_on_provider(reader, &branch, &first.provider_name, true)?
            .ok_or_else(missing)?;
        let before = i64::from(pressed.message_sequence).max(opened.unwrap_or(queued)) + 1;
        let (mut lead, revision) = read_lead_revision(reader, &id, before)?.ok_or_else(missing)?;
        if lead.binding.provider_name != binding.provider_name {
            return Err(missing());
        }
        // A pinned conversation can have moved since this message. Never
        // turn a lead that follows the current account into a pinned one.
        if let Some(pin) = &mut lead.binding.provider_account_id {
            pin.clone_from(&binding.spawn_config.provider_account_id);
        }
        (lead, binding, revision, before)
    };
    Ok(Conversation {
        lead,
        binding,
        owners,
        selection: Selection {
            current: current.sequence,
            revision,
            before,
            queued,
        },
        runs,
    })
}
