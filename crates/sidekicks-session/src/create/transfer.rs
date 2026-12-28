//! A transfer freezes the readable session on its current owner. The receiver prepares local
//! files and an inert provider history before committing the new binding and ownership together.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::artifacts::attachment_reference::MessageAttachmentSummary;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::manifest::ArtifactManifest;
use sidekicks_contracts::artifacts::operations::ArtifactPictureSize;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::plan::PlanId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::events::SessionCreatedParent;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{SessionShape, SessionState};
use sidekicks_contracts::session::transfer::{SessionTransferMode, SessionTransferPlan};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::transfer::{NativeHistory, NativeSource};
use sidekicks_provider::runtime_binding::store::RuntimeBindingStoreError;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::projection::SessionProjectionFold;
use sidekicks_store::events::session::appender::SessionEventAppendError;
use sidekicks_store::events::session::read::SessionEventReads;
use sidekicks_workspace::git::{links, transfer};
use sidekicks_workspace::working_folder::{SessionWorkingFolder, read_working_folder};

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
mod state;
mod workspace;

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
    /// Original PDF and page count for a generated preview.
    pub preview_of: Option<(ArtifactId, u32)>,
}

/// The artifact service holds the affected objects against reclamation through the append.
pub struct TransferFiles {
    /// Manifests and references to write with the session.
    pub statements: Vec<WriteStatement>,
    /// The payload service's per-object exclusions.
    pub holds: Box<dyn Send>,
}

/// The content store selects only files named by this session's history and drafts.
pub trait TransferAttachments: Send + Sync + 'static {
    /// Give the local fork its own references to the selected immutable payloads.
    fn inherit(
        &self,
        reader: &Connection,
        ids: &mut TransferIds,
        files: &AttachmentSelection,
    ) -> Result<Vec<WriteStatement>, TransferError>;
    /// Copy selected originals and previews into the private operation directory.
    fn capture(
        &self,
        reader: &Connection,
        root: &Path,
        session: SessionId,
        files: &AttachmentSelection,
    ) -> Result<Vec<PathBuf>, TransferError>;
    /// Verify the selected files. Only activation may publish them in the local store.
    fn restore(
        &self,
        reader: &Connection,
        root: &Path,
        ids: &mut TransferIds,
        files: &AttachmentSelection,
        activate: bool,
    ) -> Result<TransferFiles, TransferError>;
    /// Reuse the artifact owner's plan fold for historical proposals and decisions.
    fn plans(&self, session: SessionId) -> Box<dyn SessionProjectionFold>;
}

/// A covered picture can leave a historical publication after its original bytes are
/// withdrawn. A stored file on a message, plan or draft must always be present.
#[derive(Default)]
pub struct AttachmentSelection {
    /// Files required to read the conversation.
    pub required: HashSet<ArtifactId>,
    /// Other publications, restricted to the session's surviving manifests.
    pub published: HashSet<ArtifactId>,
}

impl AttachmentSelection {
    pub(super) fn include(&mut self, event: &SessionEvent) {
        match event {
            SessionEvent::UserMessageSent(sent) => {
                for item in &sent.attachments {
                    if let MessageAttachmentSummary::Stored(file) = item {
                        self.required.insert(file.artifact_id);
                    }
                }
                if let Some(plan) = &sent.plan_message {
                    self.required.extend(plan.seed_artifact_id);
                }
            }
            SessionEvent::PlanProposed(row) => {
                self.required.insert(row.artifact_id);
            }
            SessionEvent::ArtifactPublished(row) if row.workflow_run_id.is_none() => {
                self.published.extend(row.artifact_id);
                self.published.extend(row.diff_artifact_id);
            }
            _ => {}
        }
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
    pub(super) fn message(&mut self, body: &mut QueueItemBody) -> Result<(), TransferError> {
        if let QueueItemBody::Message(message) = body
            && let Some(attachments) = &mut message.attachments
        {
            for id in &mut attachments.0 {
                *id = self.artifact(*id)?;
            }
        }
        if let QueueItemBody::PlanMessage { plan_message, .. } = body {
            plan_message.plan_id =
                PlanId::new(&self.map(plan_message.plan_id)).map_err(|_| changed())?;
            plan_message.seed_artifact_id = plan_message
                .seed_artifact_id
                .map(|id| self.artifact(id))
                .transpose()?;
        }
        Ok(())
    }

    fn copying(&self) -> bool {
        self.source != self.destination
    }

    /// An independent copy always maps the same original id to the same fresh id.
    pub fn map(&mut self, id: impl ToString) -> String {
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
}

struct Source {
    capture: Capture,
    folder: SessionWorkingFolder,
    native: Option<NativeSource>,
    files: Vec<PathBuf>,
}

impl SessionForks {
    /// Freeze a single readable prefix and all selected files. A changed head refuses capture.
    pub async fn capture_transfer(
        &self,
        root: &Path,
        plan: &SessionTransferPlan,
        destination: SessionId,
    ) -> Result<Vec<PathBuf>, TransferError> {
        if !plan.matches_destination(destination) {
            return Err(changed());
        }
        let staged = root.to_owned();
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
                    || events.read_head(&session).map_err(ForkError::from)? != Some(head)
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
                if leg.lead.binding.provider_name != selected.provider {
                    return Err(changed());
                }
                let owners = leg
                    .binding
                    .as_ref()
                    .map(|binding| ConversationRuns::lead(&snapshot, session, &binding.id, head))
                    .transpose()?;
                let run = leg.binding.as_ref().map(|binding| binding.run_id);
                let native = leg
                    .binding
                    .map(|binding| {
                        Ok::<_, TransferError>(NativeSource {
                            account: binding.spawn_config.provider_account_id,
                            place: record.place.clone(),
                            runtime_metadata: binding.runtime_metadata,
                            native: binding.resume_handle.ok_or_else(changed)?,
                        })
                    })
                    .transpose()?;
                let folder = read_working_folder(&snapshot, &session).map_err(ForkError::from)?;
                let state = SessionStateCapture::read(&snapshot, session, &*damaged)?;
                let (mut lead, mut history, mut ids) =
                    history::capture(&snapshot, &*damaged, &selected, &staged, owners.as_ref())?;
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
                            .map_err(|_| changed())?;
                    history.parent = Some(SessionCreatedParent {
                        session_id: session,
                        title,
                        anchor_cursor,
                    });
                }
                let files = store.capture(&snapshot, &staged.join("attachments"), session, &ids)?;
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
                    },
                    folder,
                    native,
                    files,
                })
            })
            .await?;
        let mut files = source.files;
        let mut capture = source.capture;
        files.push(root.join("history"));
        let (working_files, workspace) = self.capture_workspace(root, plan, &source.folder).await?;
        capture.workspace = workspace;
        files.extend(working_files);
        if let Some(source) = source.native {
            let driver = self.creation.providers.lookup(&plan.provider)?;
            let reader = driver.conversation_reader().ok_or_else(no_store)?;
            let directory = files::private_folder(root.join("native")).await?;
            let history = reader.capture(source, directory.clone()).await?;
            files.extend(history.files(&directory));
            capture.native = Some(history);
        }
        let path = root.join("session");
        let output = path.clone();
        tokio::task::spawn_blocking(move || files::write(&output, &capture))
            .await
            .map_err(io::Error::other)??;
        files.push(path);
        self.verify_transfer(root, plan).await?;
        Ok(files)
    }

    /// Recheck state that can change independently of the log before relinquishing a move.
    pub async fn verify_transfer(
        &self,
        root: &Path,
        plan: &SessionTransferPlan,
    ) -> Result<(), TransferError> {
        let session = plan.session_id;
        let path = root.join("session");
        let plan = plan.clone();
        let damaged = Arc::clone(&self.read_damaged_from_sequence);
        let check = self
            .creation
            .reads
            .read(ReadLength::Long, move |reader| {
                let capture: Capture = files::read(&path)?;
                let snapshot = reader.unchecked_transaction()?;
                let head: Option<i64> = snapshot.query_row(
                    "SELECT MAX(sequence) FROM session_events WHERE session_id=?",
                    [session.to_string()],
                    |row| row.get(0),
                )?;
                if head != Some(i64::from(plan.revision))
                    || capture.state != SessionStateCapture::read(&snapshot, session, &*damaged)?
                    || capture.plan != plan
                {
                    return Err(changed());
                }
                let folder = read_working_folder(&snapshot, &session).map_err(ForkError::from)?;
                Ok((folder, capture.workspace))
            })
            .await?;
        if let (folder, Some(revision)) = check {
            self.verify_workspace(&folder, &revision).await?;
        }
        Ok(())
    }

    /// Verify the full destination while the transfer can still be canceled safely.
    pub async fn prepare_transfer(
        &self,
        root: &Path,
        plan: &SessionTransferPlan,
        destination: SessionId,
    ) -> Result<(), TransferError> {
        self.install_transfer(root, plan, destination, None).await
    }

    /// Append the history, native binding, workspace and durable receipt in one transaction.
    pub async fn activate_transfer(
        &self,
        root: &Path,
        plan: &SessionTransferPlan,
        destination: SessionId,
        receipt: Vec<WriteStatement>,
    ) -> Result<(), TransferError> {
        if receipt.is_empty() {
            return Err(changed());
        }
        self.install_transfer(root, plan, destination, Some(receipt))
            .await
    }
}

fn no_store() -> TransferError {
    TransferError::Refused("This provider cannot transfer conversations")
}

fn changed() -> TransferError {
    TransferError::Refused("Session changed · Review the transfer again")
}
