//! A transfer freezes the readable session on its current owner. The receiver prepares local
//! files and an inert provider history before committing the new binding and ownership together.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::artifacts::attachment_reference::MessageAttachmentSummary;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::manifest::ArtifactManifest;
use sidekicks_contracts::artifacts::operations::ArtifactPictureSize;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::plan::PlanId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::PlanMessageKind;
use sidekicks_contracts::session::draft::SessionAttachmentSummary;
use sidekicks_contracts::session::events::SessionCreatedParent;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{SessionShape, SessionState};
use sidekicks_contracts::session::transfer::{SessionTransferMode, SessionTransferPlan};
use sidekicks_contracts::workflow::definition::item::WorkflowBinaryRef;
use sidekicks_contracts::workflow::run::events::WorkflowResultsPostedPayload;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::transfer::{NativeGuard, NativeHistory, NativeSource};
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_provider::runtime_binding::store::RuntimeBindingStoreError;
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_store::data_folder::transfer::MoveMarker;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::projection::SessionProjectionFold;
use sidekicks_store::events::session::appender::SessionEventAppendError;
use sidekicks_store::events::session::ownership::writable_sql;
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, SessionEventReads};
use sidekicks_workspace::git::{links, transfer};
use sidekicks_workspace::working_folder::{SessionWorkingFolder, read_working_folder};
use tokio_util::sync::CancellationToken;

use self::state::SessionStateCapture;
use super::SessionCreateError;
use super::fork::{ForkError, SessionForks};
use crate::queue_store::QueueItemBody;
use crate::run::conversation_anchors::ConversationRuns;
use crate::run::stored_leg::read_lead_binding_on;
use crate::service::read_session_record;

mod destination;
mod files;
mod helpers;
mod history;
mod seed;
mod state;
pub(crate) mod transcript;
mod workspace;

pub use files::{read as read_transfer_file, write_transfer_file};
pub use seed::{AdmittedSeed, read_admitted_seed};
pub use transcript::TranscriptCopy;

/// A refused operation leaves ownership with the source until cutover. A failure after
/// cutover must retry the same operation on the destination.
#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    /// Selection no longer describes a consistent session.
    #[error("{0}")]
    Refused(&'static str),
    /// The session or account is unavailable.
    #[error(transparent)]
    Domain(#[from] DomainError),
    /// A record was unreadable.
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
    /// The snapshot could not be opened.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The saved selection could not be decoded.
    #[error(transparent)]
    Record(#[from] serde_json::Error),
    /// The capture or a selected file was unavailable.
    #[error(transparent)]
    File(#[from] io::Error),
    /// The native provider could not verify continuity.
    #[error(transparent)]
    Driver(#[from] DriverError),
    /// The destination account or project changed.
    #[error(transparent)]
    Creation(#[from] SessionCreateError),
    /// The original log could not be copied safely.
    #[error(transparent)]
    History(#[from] ForkError),
    /// The association with the native conversation could not be stored.
    #[error(transparent)]
    Binding(#[from] RuntimeBindingStoreError),
    /// The workspace could not be reproduced.
    #[error(transparent)]
    Workspace(#[from] transfer::TransferError),
    /// A request association could not be verified.
    #[error(transparent)]
    Link(#[from] links::LinkError),
    /// The session and receipt did not commit.
    #[error(transparent)]
    Append(#[from] SessionEventAppendError),
}

/// A version of the selected chat directory or one of its descendants.
#[derive(Serialize, Deserialize)]
pub enum ChatEntry {
    /// The directory selected for transfer.
    Root,
    /// A file or directory under the selection.
    Relative(FilesystemPath),
}

/// The held chat folder and its ordered versions, including versions whose
/// publication events belong to other sessions or disappeared during purge.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ChatVersions {
    /// The sender's current managed mount. The receiver chooses a fresh one.
    pub mount: RepoMountId,
    /// Binds the owners, paths, numbers, payloads and previews to this session.
    pub digest: [u8; 32],
}

/// The transferable subset of an artifact. A receiving store always chooses its own paths.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferAttachment {
    /// The original publication.
    pub manifest: ArtifactManifest,
    /// The media type recorded by the ingest worker.
    pub media_type: String,
    /// Dimensions of a picture.
    pub size: Option<ArtifactPictureSize>,
    /// The plan whose text this artifact holds.
    pub plan: Option<PlanId>,
    /// The version group relative to the selected chat working folder.
    pub workspace_path: Option<ChatEntry>,
    /// One-based position on the original path. Ungrouped files have version one.
    pub version: i64,
    /// Original PDF and page count for a generated preview.
    pub preview_of: Option<(ArtifactId, u32)>,
}

/// The artifact service holds the affected objects against reclamation through the append.
pub struct TransferFiles {
    /// Manifests and references to write with the session.
    pub statements: Vec<WriteStatement>,
    /// The payload service's per-object exclusions.
    pub holds: Box<dyn Send>,
    /// Verified bytes to publish only after recording cleanup ownership.
    pub transcript: Option<TranscriptCopy>,
}

/// A local copy owns the new transcript only after its birth commits.
pub struct InheritedFiles {
    /// Insert the immutable references with the copied history.
    pub statements: Vec<WriteStatement>,
    /// A private copy deferred until the birth is ready to commit.
    pub transcript: Option<TranscriptCopy>,
}

/// Where to restore transferred attachments and whether to publish them.
pub struct RestoreDestination {
    /// Only activation publishes verified payloads in the local store.
    pub activate: bool,
    /// A chat's fresh mount and the versions recorded on the source.
    pub chat: Option<(RepoMountId, ChatVersions)>,
}

/// The content store selects this session's history, drafts and current chat versions.
pub trait TransferAttachments: Send + Sync + 'static {
    /// Give the local fork its own references to the selected immutable payloads.
    fn inherit(
        &self,
        reader: &Connection,
        ids: &mut TransferIds,
        files: &AttachmentSelection,
    ) -> Result<InheritedFiles, TransferError>;
    /// Copy selected originals and previews into the private operation directory.
    fn capture(
        &self,
        reader: &Connection,
        root: &StoredTree,
        session: SessionId,
        folder: &SessionWorkingFolder,
        files: &AttachmentSelection,
        cancel: &CancellationToken,
    ) -> Result<(Vec<PathBuf>, Option<ChatVersions>), TransferError>;
    /// Recheck shared history even when no events were appended to this session.
    fn verify_versions(
        &self,
        reader: &Connection,
        session: SessionId,
        folder: &SessionWorkingFolder,
        expected: Option<ChatVersions>,
        cancel: &CancellationToken,
    ) -> Result<(), TransferError>;
    /// Verify the selected files. Only activation may publish them in the local store.
    fn restore(
        &self,
        reader: &Connection,
        root: &StoredTree,
        ids: &mut TransferIds,
        files: &AttachmentSelection,
        destination: RestoreDestination,
        cancel: &CancellationToken,
    ) -> Result<TransferFiles, TransferError>;
    /// Reuse the artifact owner's plan fold for historical proposals and decisions.
    fn plans(&self, session: SessionId) -> Box<dyn SessionProjectionFold>;
}

/// A covered picture can leave a historical publication after its original bytes are
/// withdrawn. A stored file on a message, result, plan or draft must always be present.
#[derive(Default)]
pub struct AttachmentSelection {
    /// Files required to read the conversation.
    pub required: HashSet<ArtifactId>,
    /// Other publications, restricted to the session's surviving manifests.
    pub published: HashSet<ArtifactId>,
    /// Only saved files named by a results post belong to the conversation.
    pub posted: HashMap<ArtifactId, (WorkflowRunId, WorkflowBinaryRef)>,
    /// File facts already displayed on sent messages.
    pub sent: HashMap<ArtifactId, SessionAttachmentSummary>,
    /// Seed artifact, plan and its original planning session. A hand-off
    /// supplies no local proposal or proposing run.
    pub seeds: HashMap<ArtifactId, (PlanId, SessionId)>,
    // Earlier attempts can also appear as admitted in a copied history.
    attempts: seed::Attempts,
    /// Plan, proposing run and digest of the text recorded in the conversation.
    pub plans: HashMap<ArtifactId, (PlanId, RunId, [u8; 32])>,
}

impl AttachmentSelection {
    pub(super) fn include(&mut self, event: &SessionEvent) -> Result<(), TransferError> {
        if let SessionEvent::UserMessageSent(sent) = event {
            for item in &sent.attachments {
                if let MessageAttachmentSummary::Stored(file) = item {
                    self.required.insert(file.artifact_id);
                    self.sent.insert(file.artifact_id, file.clone());
                }
            }
            if let Some(plan) = &sent.plan_message {
                self.required.extend(plan.seed_artifact_id);
                if plan.kind == PlanMessageKind::Seed && sent.queue_item_id.is_none() {
                    return Err(changed());
                }
            }
        } else if let SessionEvent::PlanProposed(row) = event {
            self.required.insert(row.artifact_id);
            self.plans.insert(
                row.artifact_id,
                (
                    row.plan_id,
                    row.run_id,
                    Sha256::digest(row.text.as_bytes()).into(),
                ),
            );
        } else if let SessionEvent::WorkflowResultsPosted(post) = event {
            for file in &post.files {
                self.required.insert(file.artifact_id);
                let (owner, first) = self
                    .posted
                    .entry(file.artifact_id)
                    .or_insert_with(|| (post.workflow_run_id, file.clone()));
                if *owner != post.workflow_run_id || *first != *file {
                    return Err(TransferError::Refused(
                        "The workflow result files are inconsistent",
                    ));
                }
            }
        } else if let SessionEvent::ArtifactPublished(row) = event {
            self.published.extend(row.artifact_id);
            self.published.extend(row.diff_artifact_id);
        }
        Ok(())
    }
}

/// Destination identities shared by history, drafts, plans and their artifact records.
pub struct TransferIds {
    /// The session allowed to supply records for this operation.
    pub source: SessionId,
    /// The session to receive them. A move retains the source identity.
    pub destination: SessionId,
    pub(super) mapped: std::collections::HashMap<String, String>,
}

impl TransferIds {
    /// Keep a posted result tied to its historical step parent and copied manifests.
    pub(super) fn workflow_result(
        &mut self,
        post: &mut WorkflowResultsPostedPayload,
    ) -> Result<(), TransferError> {
        post.workflow_run_id =
            WorkflowRunId::new(&self.map(&post.workflow_run_id)).map_err(invalid_field)?;
        for file in &mut post.files {
            file.artifact_id = self.artifact(file.artifact_id)?;
        }
        Ok(())
    }

    pub(super) fn message(&mut self, body: &mut QueueItemBody) -> Result<(), TransferError> {
        if let QueueItemBody::Message(message) = body {
            if let Some(id) = &mut message.answers_question_id {
                *id = sidekicks_contracts::question::QuestionId::new(&self.map(id))
                    .map_err(invalid_field)?;
            }
            if let Some(attachments) = &mut message.attachments {
                for id in &mut attachments.0 {
                    *id = self.artifact(*id)?;
                }
            }
        }
        if let QueueItemBody::PlanMessage { plan_message, .. } = body {
            plan_message.plan_id =
                PlanId::new(&self.map(&plan_message.plan_id)).map_err(invalid_field)?;
            plan_message.seed_artifact_id = plan_message
                .seed_artifact_id
                .map(|id| self.artifact(id))
                .transpose()?;
        }
        Ok(())
    }

    pub(super) fn copied_run(&self, run: RunId) -> Option<RunId> {
        self.mapped
            .get(&run.to_string())
            .and_then(|id| RunId::new(id).ok())
    }

    fn copying(&self) -> bool {
        self.source != self.destination
    }

    /// An independent copy always maps the same original id to the same fresh id.
    pub fn map(&mut self, id: &(impl std::fmt::Display + ?Sized)) -> String {
        let id = id.to_string();
        if !self.copying() {
            return id;
        }
        self.mapped
            .entry(id)
            .or_insert_with(|| sidekicks_contracts::wire::id::mint_uuid_v7().to_string())
            .clone()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Capture {
    plan: SessionTransferPlan,
    destination: SessionId,
    shape: SessionShape,
    lead: AgentSubscribeEntry,
    run: Option<RunId>,
    state: SessionStateCapture,
    history: history::Inventory,
    native: Option<NativeHistory>,
    workspace: Option<sidekicks_contracts::release_manifest::Sha256Hex>,
    versions: Option<ChatVersions>,
}

struct Source {
    capture: Capture,
    folder: SessionWorkingFolder,
    native: Option<NativeSource>,
    files: Vec<PathBuf>,
}

/// Returns the frozen head if the selected revision still exists and only local billing
/// followed it. Missing or damaged history invalidates the capture. Fails on a database error.
pub fn frozen_head(
    reader: &Connection,
    damaged: &DamagedFromSequenceReader,
    session: SessionId,
    revision: i64,
) -> rusqlite::Result<Option<i64>> {
    if damaged(&session).is_some() {
        return Ok(None);
    }
    reader.query_row(
        &format!(
            "SELECT CASE WHEN MIN(sequence)=?2 AND COUNT(*)=MAX(sequence)-?2+1
                AND COUNT(*) FILTER (WHERE sequence>?2 AND
                    (historical OR type NOT IN (?3,?4)))=0
                THEN MAX(sequence) END
             FROM session_events WHERE session_id=?1 AND sequence>=?2 AND NOT ({})",
            writable_sql("?1")
        ),
        rusqlite::params![
            session.text().as_str(),
            revision,
            SessionEventType::UsageTokenCountRecorded.as_str(),
            SessionEventType::UsageCostUpdated.as_str(),
        ],
        |row| row.get(0),
    )
}

impl SessionForks {
    /// Capture the frozen conversation prefix and all selected files.
    pub async fn capture_transfer(
        &self,
        root: &StoredTree,
        plan: &SessionTransferPlan,
        destination: SessionId,
        cancel: &CancellationToken,
    ) -> Result<Vec<PathBuf>, TransferError> {
        if !plan.matches_destination(destination) {
            return Err(changed());
        }
        check_cancel(cancel)?;
        let attachments = files::private_folder(root, "attachments").await?;
        let staged = root.clone();
        let stop = cancel.clone();
        let selected = plan.clone();
        let damaged = Arc::clone(&self.read_damaged_from_sequence);
        let store = Arc::clone(&self.attachments);
        let source = self
            .creation
            .reads
            .read(ReadLength::Long, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let session = selected.session_id;
                let events = SessionEventReads::new(&snapshot, &*damaged);
                let head = i64::from(selected.revision);
                let record = read_session_record(&snapshot, &session)?
                    .ok_or(TransferError::Refused("Session unavailable"))?;
                if record.state != SessionState::Active
                    || record.workflow_definition_id.is_some()
                    || record.pending_working_folder.is_some()
                    || frozen_head(&snapshot, &*damaged, session, head)?.is_none()
                    || (record.shape == SessionShape::Project) != selected.project_id.is_some()
                {
                    return Err(changed());
                }
                let leg = read_lead_binding_on(
                    &snapshot,
                    &session,
                    events.read_bound(&session, None),
                    None,
                    true,
                )?
                .ok_or_else(changed)?;
                if leg.lead.binding.provider_name != selected.provider
                    || (selected.follow_current && leg.lead.binding.provider_account_id.is_some())
                {
                    return Err(changed());
                }
                let owners = leg
                    .binding
                    .as_ref()
                    .map(|binding| ConversationRuns::lead(&snapshot, session, &binding.id, head))
                    .transpose()?;
                let run = leg.binding.as_ref().map(|binding| binding.run_id);
                let native = native_source(leg.binding, record.place)?;
                let folder = read_working_folder(&snapshot, &session).map_err(ForkError::from)?;
                let state = SessionStateCapture::read(&snapshot, &selected, &*damaged, &stop)?;
                let (mut lead, mut history, mut ids) = history::capture(
                    &snapshot,
                    &*damaged,
                    &selected,
                    &staged,
                    owners.as_ref(),
                    &stop,
                )?;
                if lead.agent_id != leg.lead.agent_id || (native.is_none() && history.has_messages)
                {
                    return Err(TransferError::Refused(
                        "Open the provider conversation before moving it",
                    ));
                }
                lead.binding = leg.lead.binding;
                lead.binding.provider_account_id = None;
                state.attachments(&mut ids.required);
                if selected.mode == SessionTransferMode::Copy {
                    let title = snapshot.query_row(
                        &format!(
                            "SELECT {} FROM sessions WHERE id=?",
                            *crate::directory::lookups::DISPLAY_TITLE
                        ),
                        [session.to_string()],
                        |row| row.get(0),
                    )?;
                    let anchor_cursor =
                        sidekicks_contracts::session::event_cursor::encode_event_cursor(head)
                            .map_err(invalid_field)?;
                    history.parent = Some(SessionCreatedParent {
                        session_id: session,
                        title,
                        anchor_cursor,
                    });
                }
                let (files, versions) =
                    store.capture(&snapshot, &attachments, session, &folder, &ids, &stop)?;
                Ok(Source {
                    capture: Capture {
                        plan: selected,
                        destination,
                        shape: record.shape,
                        lead,
                        run,
                        state,
                        history,
                        native: None,
                        workspace: None,
                        versions,
                    },
                    folder,
                    native,
                    files,
                })
            })
            .await?;
        let mut files = source.files;
        let mut capture = source.capture;
        if self.files.windows.has_failed_capture(plan.session_id) {
            capture.history.note_unrecorded_command();
        }
        files.push(root.path().join("history"));
        check_cancel(cancel)?;
        let (working_files, workspace) = self
            .capture_workspace(root, plan, &source.folder, cancel)
            .await?;
        capture.workspace = workspace;
        files.extend(working_files);
        let guard = if let Some(source) = source.native {
            let driver = self.creation.providers.lookup(&plan.provider)?;
            let reader = driver.conversation_reader().ok_or_else(no_store)?;
            let directory = files::private_folder(root, "native").await?;
            let (history, guard) = reader
                .capture(source, directory.clone(), cancel.clone())
                .await?;
            files.extend(history.files(directory.path()));
            capture.native = Some(history);
            Some(guard)
        } else {
            None
        };
        check_cancel(cancel)?;
        let output = root.clone();
        tokio::task::spawn_blocking(move || files::write(&output, "session", &capture))
            .await
            .map_err(io::Error::other)??;
        files.push(root.path().join("session"));
        self.verify_snapshot(root, plan, cancel).await?;
        drop(guard);
        Ok(files)
    }

    /// Hold the verified native writer exclusion through durable relinquishment.
    pub async fn verify_transfer(
        &self,
        root: &StoredTree,
        plan: &SessionTransferPlan,
        cancel: &CancellationToken,
    ) -> Result<Option<NativeGuard>, TransferError> {
        let (source, expected) = self.verify_snapshot(root, plan, cancel).await?;
        let Some(source) = source else {
            return Ok(None);
        };
        let driver = self.creation.providers.lookup(&plan.provider)?;
        let reader = driver.conversation_reader().ok_or_else(no_store)?;
        let directory = root.descendant(&root.path().join("native"))?;
        let (actual, guard) = reader.capture(source, directory, cancel.clone()).await?;
        if Some(actual) != expected {
            return Err(changed());
        }
        root.verify()?;
        check_cancel(cancel)?;
        Ok(Some(guard))
    }

    async fn verify_snapshot(
        &self,
        root: &StoredTree,
        plan: &SessionTransferPlan,
        cancel: &CancellationToken,
    ) -> Result<(Option<NativeSource>, Option<NativeHistory>), TransferError> {
        check_cancel(cancel)?;
        let session = plan.session_id;
        let path = root.clone();
        let selected = plan.clone();
        let store = Arc::clone(&self.attachments);
        let stop = cancel.clone();
        let damaged = Arc::clone(&self.read_damaged_from_sequence);
        let (folder, revision, source, history) = self
            .creation
            .reads
            .read(ReadLength::Long, move |reader| {
                let capture: Capture = files::read(&path, "session")?;
                let snapshot = reader.unchecked_transaction()?;
                let events = SessionEventReads::new(&snapshot, &*damaged);
                if frozen_head(&snapshot, &*damaged, session, i64::from(selected.revision))?
                    .is_none()
                    || capture.state
                        != SessionStateCapture::read(&snapshot, &selected, &*damaged, &stop)?
                    || capture.plan != selected
                {
                    return Err(changed());
                }
                let leg = read_lead_binding_on(
                    &snapshot,
                    &session,
                    events.read_bound(&session, None),
                    None,
                    true,
                )?
                .ok_or_else(changed)?;
                if leg.lead.binding.provider_name != selected.provider
                    || leg.binding.as_ref().map(|binding| binding.run_id) != capture.run
                {
                    return Err(changed());
                }
                let folder = read_working_folder(&snapshot, &session).map_err(ForkError::from)?;
                store.verify_versions(&snapshot, session, &folder, capture.versions, &stop)?;
                let source = native_source(leg.binding, folder.place.clone())?;
                if source.is_some() != capture.native.is_some() {
                    return Err(changed());
                }
                Ok((folder, capture.workspace, source, capture.native))
            })
            .await?;
        if let Some(revision) = revision {
            self.verify_workspace(&folder, &revision, plan, cancel)
                .await?;
        }
        root.verify()?;
        check_cancel(cancel)?;
        Ok((source, history))
    }

    /// Verify the full destination while the transfer can still be canceled safely.
    pub async fn prepare_transfer(
        &self,
        root: &StoredTree,
        plan: &SessionTransferPlan,
        destination: SessionId,
        receipt: Vec<WriteStatement>,
        cancel: &CancellationToken,
    ) -> Result<(), TransferError> {
        self.install_transfer(root, plan, destination, receipt, None, cancel)
            .await
    }

    /// Append the history, native binding, workspace and durable receipt in one transaction.
    pub async fn activate_transfer(
        &self,
        root: &StoredTree,
        plan: &SessionTransferPlan,
        destination: SessionId,
        receipt: Vec<WriteStatement>,
        marker: &MoveMarker,
    ) -> Result<(), TransferError> {
        self.install_transfer(
            root,
            plan,
            destination,
            receipt,
            Some(marker),
            &CancellationToken::new(),
        )
        .await
    }
}

fn native_source(
    binding: Option<RuntimeBinding>,
    place: Option<sidekicks_contracts::place::Place>,
) -> Result<Option<NativeSource>, TransferError> {
    binding
        .map(|binding| {
            Ok(NativeSource {
                account: binding.spawn_config.provider_account_id,
                place,
                runtime_metadata: binding.runtime_metadata,
                native: binding.resume_handle.ok_or_else(changed)?,
            })
        })
        .transpose()
}

fn check_cancel(cancel: &CancellationToken) -> Result<(), TransferError> {
    if cancel.is_cancelled() {
        return Err(io::Error::from(io::ErrorKind::Interrupted).into());
    }
    Ok(())
}

fn no_store() -> TransferError {
    TransferError::Refused("This provider cannot transfer conversations")
}

// Preserve validation diagnostics locally without returning transferred values to a peer.
fn invalid_field(error: impl std::error::Error + 'static) -> TransferError {
    tracing::debug!(
        error = &error as &(dyn std::error::Error + 'static),
        "A session field failed transfer validation"
    );
    changed()
}

fn changed() -> TransferError {
    TransferError::Refused("Session changed · Review the transfer again")
}
