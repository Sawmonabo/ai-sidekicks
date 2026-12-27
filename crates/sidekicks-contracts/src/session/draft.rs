//! The composer's daemon-held store for one session: the unsent draft with what rides with its
//! words, the staged files, covering part of a staged picture, and the refusals staging can answer
//! with.
//!
//! The daemon holds all of it, scoped to the session, so a half-typed message and its staged files
//! reach the person's other devices and Send needs no upload step. A staged file is copied to the
//! daemon when it is staged and kept outside the checkout; from then on it is addressed by its
//! artifact id and its original path is never read again.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::definition::binding::ProviderToken;
use crate::agent::tree::ChildHandle;
use crate::artifacts::attachment_reference::{AttachmentReferenceList, MessageAttachmentSummary};
use crate::artifacts::id::ArtifactId;
use crate::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use crate::artifacts::operations::ArtifactPictureSize;
use crate::free_form_string::{FILE_PATH_MAX_LEN, FilesystemPath};
use crate::jsonrpc::refusal::RefusalCode;
use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::mcp::server::McpServerName;
use crate::method::methods;
use crate::provider::driver::commands::McpConnectionOrigin;
use crate::release_manifest::Sha256Hex;
use crate::repo::mount::WorkspaceId;
use crate::run::queue::{QueueItemId, QueuedAgentPick, QueuedSkillPick, SessionMention};
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::Never;
use crate::wire::attachment::Bytes;
use crate::wire::id::ClientUuid;
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;
use crate::wire::literal;
use crate::wire::text::{BoundedText, NonEmptyText};

/// What rides with a draft's words, in the shapes a send carries them: the files, the skill picks,
/// the output speed of its turn and the repository its run binds to. A message a Stop or an
/// interrupt returns to the composer brings its own here, so it is sent again whole.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionDraftExtras {
    /// Opening addresses retained when failed presses and queue returns share a draft.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recipients: Vec<SessionMention>,
    /// The exact session names and identities chosen with these words.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<SessionMention>,
    /// Relative paths picked in the text, for display only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_mentions: Vec<FilesystemPath>,
    /// Saved bindings picked for this draft. Typed names alone grant nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<QueuedAgentPick>,
    /// The files, in staging order, by artifact id. A returned message's files stay here as the
    /// artifacts they are and go out as the next send's `attachments`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AttachmentReferenceList")]
    pub attachments: Option<AttachmentReferenceList>,
    /// The skills picked, in the order picked.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<QueuedSkillPick>")]
    pub skills: Option<Vec<QueuedSkillPick>>,
    /// The output-speed level its turn alone runs at.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderToken")]
    pub output_speed_for_turn: Option<ProviderToken>,
    /// The repository the run its send starts binds to.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorkspaceId")]
    pub workspace_id: Option<WorkspaceId>,
}

impl SessionDraftExtras {
    /// Whether nothing rides with the words: every member absent or an empty list.
    pub fn is_empty(&self) -> bool {
        let Self {
            recipients,
            mentions,
            file_mentions,
            agents,
            attachments,
            skills,
            output_speed_for_turn,
            workspace_id,
        } = self;
        attachments
            .as_ref()
            .is_none_or(|attachments| attachments.0.is_empty())
            && skills.as_ref().is_none_or(Vec::is_empty)
            && recipients.is_empty()
            && mentions.is_empty()
            && file_mentions.is_empty()
            && agents.is_empty()
            && output_speed_for_turn.is_none()
            && workspace_id.is_none()
    }
}

/// A session's unsent draft, whole: the words and what rides with them. A draft the person saved
/// and one a Stop or an interrupt returned read the same. The text has no length limit of its own:
/// a message's limit is the send's to state, so a draft the send would take is never refused here.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionDraft {
    /// The words; empty when none are typed.
    pub text: String,
    /// What rides with the words.
    pub extras: SessionDraftExtras,
}

/// Saves a session's draft. `draft` is the whole draft and replaces the one held; an empty draft,
/// no words and no extras, clears it, which is what Send does. A save over a draft that changed
/// since `expectedRevision` is refused rather than overwriting it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|request: &Self, (): &()| {
    if request.child_handle.is_some() && !request.draft.extras.is_empty() {
        Err(garde::Error::new("a child steer holds only words"))
    } else {
        Ok(())
    }
}))]
pub struct SessionDraftUpdateRequest {
    /// The session.
    pub session_id: SessionId,
    /// The child's steer box. Omit for the lead composer.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ChildHandle")]
    pub child_handle: Option<ChildHandle>,
    /// The whole draft; an empty one clears it.
    pub draft: SessionDraft,
    /// The draft revision the save was typed over; 0 when no draft was ever held.
    pub expected_revision: SafeInt<0>,
}

/// The draft's new revision and when the daemon stored it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionDraftUpdateResponse {
    /// The session.
    pub session_id: SessionId,
    /// The draft's new revision.
    pub revision: SafeInt<1>,
    /// When the draft was stored.
    #[garde(dive)]
    pub updated_at: WireInstant,
}

/// `session.draft.subscribe`: follows a session's draft, the draft held now and again after each
/// change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionDraftSubscribeRequest {
    /// The session.
    pub session_id: SessionId,
    /// The child's steer box. Omit for the lead composer.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ChildHandle")]
    pub child_handle: Option<ChildHandle>,
}

/// A session's draft as the daemon holds it, with its revision: an empty draft at revision 0
/// before any draft was held.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct HeldSessionDraft {
    /// Revision before the uninterrupted run of prepends, cleared on a whole-draft save.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub return_base_revision: Option<SafeInt<0>>,
    /// A committed undelivered Edit at the front of this revision.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "QueueItemId")]
    pub edited_queue_item_id: Option<QueueItemId>,
    /// Earlier Edits whose skill spellings can still be held by the originating composer.
    /// Oldest first, within the same uninterrupted set of returns as the front message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier_edited_queue_item_ids: Vec<QueueItemId>,
    /// Files of messages handed back to this draft, resolved alongside the staged set on session.read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub returned_attachments: Vec<MessageAttachmentSummary>,
    /// The draft, whole.
    pub draft: SessionDraft,
    /// Its revision.
    pub revision: SafeInt<0>,
}

/// One staged file as the daemon holds it. Every member is what the daemon found in the bytes it
/// copied, never what the caller declared: the name it stored the file under, the media type it
/// read from the bytes, and the size it measured.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionAttachmentSummary {
    /// The staged file's artifact.
    pub artifact_id: ArtifactId,
    /// The name the daemon stored it under.
    pub file_name: BoundedText<1, FILE_PATH_MAX_LEN>,
    /// The media type read from its bytes.
    pub mime_type: NonEmptyText,
    /// Its size in bytes, as measured.
    pub size_bytes: SafeInt<0>,
    /// Number of annotations on a picture sent from Preview.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub mark_count: Option<SafeInt<1>>,
}

/// One thing to stage: a local file, an uploaded file or a resource a tool server
/// publishes. A path reaches the daemon only from the main process or the command line; a
/// resource's address names it on its server and is never read as a path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SessionAttachmentItem {
    /// A fully written stream. Staging completes it in the transaction that adds the chip.
    Upload {
        /// The key used to start the stream on this session.
        client_staging_id: ClientUuid,
        /// The authenticated device's uncommitted stream.
        ingest_id: NonEmptyText,
        /// The original name for per-item refusals, including an interrupted transfer.
        file_name: BoundedText<1, FILE_PATH_MAX_LEN>,
    },
    /// A file, by its path.
    File {
        /// The client's id for this one item, so a retried stage never stages it twice.
        client_staging_id: ClientUuid,
        /// The file's path.
        path: FilesystemPath,
        /// Display name for a paste or a covered copy held under a private temporary name.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "BoundedText<1, FILE_PATH_MAX_LEN>")]
        file_name: Option<BoundedText<1, FILE_PATH_MAX_LEN>>,
        /// Never present on a file.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        origin: Option<Never>,
    },
    /// A resource a tool server publishes.
    McpResource {
        /// The client's id for this one item, so a retried stage never stages it twice.
        client_staging_id: ClientUuid,
        /// The session's name for the server.
        server_name: McpServerName,
        /// The resource's own address on the server.
        uri: NonEmptyText,
        /// The listed connection and registration. Absent when the provider reads the URI itself.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "McpConnectionOrigin")]
        origin: Option<McpConnectionOrigin>,
        /// Retry only this previously refused content, under a new staging id.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SessionResourcePart")]
        part: Option<SessionResourcePart>,
    },
}

/// Stages files for the next message. The count is not limited here: a pick over the message's
/// limit stages as many as fit and refuses each of the rest by name; an empty list is refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionAttachmentAddRequest {
    /// The session.
    pub session_id: SessionId,
    /// The things to stage; at least one.
    pub items: BoundedVec<SessionAttachmentItem, 1, { usize::MAX }>,
}

ts_constants! {
    /// A draft save carrying a revision that is no longer the draft's current one.
    SESSION_DRAFT_REVISION_STALE_CODE = RefusalCode::SessionDraftRevisionStale;
    /// The code for a file the session cannot stage.
    SESSION_ATTACHMENT_REFUSED_CODE = RefusalCode::SessionAttachmentRefused;
}

literal! {
    /// The code of an item the session could not stage.
    pub enum SessionAttachmentRefusedCode = const RefusalCode::SessionAttachmentRefused.as_str();
    /// The code of a file the free disk cannot hold even with nothing else being taken.
    pub enum ArtifactTooLargeCode = const RefusalCode::ArtifactTooLarge.as_str();
    /// The code of a file that only waits on the files already being taken.
    pub enum ArtifactIngestCapacityExhaustedCode =
        const RefusalCode::ArtifactIngestCapacityExhausted.as_str();
}

literal! {
    /// The message already carries as many files as the provider takes.
    pub enum CountLimitReason = "countLimit";
    /// The provider refused, by its own limit or policy.
    pub enum ProviderRefusedReason = "providerRefused";
    /// The copy to the daemon did not complete.
    pub enum CopyFailedReason = "copyFailed";
}

/// Why the session would not stage a file, by a rule of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionAttachmentLimitReason {
    /// A folder was offered; an agent reads a folder where it is.
    Folder,
    /// The session's provider accepts no files.
    ProviderTakesNoAttachments,
    /// A card above the composer is waiting on the person.
    CardWaiting,
}

/// The message already carries as many files as the provider takes, with that number, which the
/// refusal line names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct SessionAttachmentCountRefusal {
    /// Always `session.attachment.refused`.
    pub code: SessionAttachmentRefusedCode,
    /// Always `countLimit`.
    pub reason: CountLimitReason,
    /// How many files a message takes.
    pub limit: SafeInt<1>,
}

/// A session rule refused the item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct SessionAttachmentLimitRefusal {
    /// Always `session.attachment.refused`.
    pub code: SessionAttachmentRefusedCode,
    /// The rule.
    pub reason: SessionAttachmentLimitReason,
}

/// The provider would not take the file: its own limit, or its refusal of a picture.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct SessionAttachmentProviderRefusal {
    /// Always `session.attachment.refused`.
    pub code: SessionAttachmentRefusedCode,
    /// Always `providerRefused`.
    pub reason: ProviderRefusedReason,
    /// The provider's own words, shown as given.
    pub provider_message: NonEmptyText,
}

/// The copy to the daemon did not complete.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct SessionAttachmentCopyFailure {
    /// Always `session.attachment.refused`.
    pub code: SessionAttachmentRefusedCode,
    /// Always `copyFailed`.
    pub reason: CopyFailedReason,
    /// The daemon's own cause, the text after `·` on the refusal line.
    pub detail: NonEmptyText,
}

/// The free disk cannot hold the file even with nothing else being taken.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct SessionAttachmentDiskFull {
    /// Always `artifact.tooLarge`.
    pub code: ArtifactTooLargeCode,
    /// The room the disk has, in bytes.
    pub available_bytes: SafeInt<0>,
}

/// The file only waits on the files already being taken.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct SessionAttachmentIngestBusy {
    /// Always `artifact.ingest.capacityExhausted`.
    pub code: ArtifactIngestCapacityExhaustedCode,
}

/// Why one item was not staged: a message's file count with its limit, another session rule, the
/// provider's refusal with its words, a failed copy with the daemon's cause, a disk too full with
/// the room it has, or the ingest being busy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum SessionAttachmentRefusalCause {
    /// The file count's limit.
    CountLimit(SessionAttachmentCountRefusal),
    /// Another session rule.
    Limit(SessionAttachmentLimitRefusal),
    /// The provider's refusal.
    ProviderRefused(SessionAttachmentProviderRefusal),
    /// A failed copy.
    CopyFailed(SessionAttachmentCopyFailure),
    /// A disk too full.
    DiskFull(SessionAttachmentDiskFull),
    /// The ingest is busy.
    IngestBusy(SessionAttachmentIngestBusy),
}

/// Identifies one content in a resource without retaining its address or bytes in the draft.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionResourcePart {
    /// Original zero-based position in the server's answer.
    pub index: SafeInt<0>,
    /// Opaque identity of this selection and content.
    pub digest: Sha256Hex,
    /// The actual length of this content, independent of the advertised resource size.
    pub size_bytes: SafeInt<0>,
}

/// One item the daemon did not stage, by the name the refusal line shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionAttachmentRefusal {
    /// The client's id for the item.
    pub client_staging_id: ClientUuid,
    /// The name the refusal line shows.
    pub name: NonEmptyText,
    /// Present for a single refused content of a successful resource read.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionResourcePart")]
    pub part: Option<SessionResourcePart>,
    /// Why it was not staged.
    pub cause: SessionAttachmentRefusalCause,
}

/// One file staged for a requested item. A resource can yield several files under the same id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StagedSessionAttachment {
    /// The client's id for the item.
    pub client_staging_id: ClientUuid,
    /// The artifact holding this file.
    pub artifact_id: ArtifactId,
}

/// The session's staged set after the add and the outcome of this request alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionAttachmentAddResponse {
    /// The session.
    pub session_id: SessionId,
    /// All files currently staged in the session.
    pub attachments: Vec<SessionAttachmentSummary>,
    /// This request's files, including earlier copies on retry, in item and resource content order.
    pub staged: Vec<StagedSessionAttachment>,
    /// This request's refused items or resource contents.
    pub refused: Vec<SessionAttachmentRefusal>,
}

/// Remove one staged artifact or cancel a pending pick with all its contents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum SessionAttachmentRemoveRequest {
    /// Unstage one chip without removing the artifact itself.
    Staged {
        /// The owning session.
        session_id: SessionId,
        /// The artifact to unstage.
        artifact_id: ArtifactId,
    },
    /// Withdraw a pick before the caller knows its artifact ids.
    Pending {
        /// The owning session.
        session_id: SessionId,
        /// The original add's id for this pick alone.
        client_staging_id: ClientUuid,
    },
}

/// The whole staged set left after the removal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionAttachmentRemoveResponse {
    /// The session.
    pub session_id: SessionId,
    /// The staged set.
    pub attachments: Vec<SessionAttachmentSummary>,
}

/// One box to cover, in the picture's own pixels from its top-left corner; never empty.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionAttachmentCoverBox {
    /// The left edge.
    pub x: SafeInt<0>,
    /// The top edge.
    pub y: SafeInt<0>,
    /// The width; at least one.
    pub width: SafeInt<1>,
    /// The height; at least one.
    pub height: SafeInt<1>,
}

/// Covers parts of a staged picture before Send. The daemon draws the boxes into the pixels, stores
/// the covered copy as a new artifact that takes the old one's place in the staged set, and deletes
/// the uncovered copy, so the provider only ever receives the covered picture. A picture already
/// sent cannot be covered; an empty box list is refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionAttachmentCoverRequest {
    /// The staged picture.
    pub attachment_id: ArtifactId,
    /// The boxes to cover; at least one.
    pub boxes: BoundedVec<SessionAttachmentCoverBox, 1, { usize::MAX }>,
}

/// The covered copy, which is now the staged attachment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionAttachmentCoverResponse {
    /// The covered copy.
    pub attachment: SessionAttachmentSummary,
}

/// A second preview of the same pick with the boxes permanently drawn into its pixels.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionAttachmentPreviewCover {
    /// The preview's digest. A changed source cannot be covered using stale coordinates.
    pub digest: NonEmptyText,
    /// Boxes in oriented picture pixels.
    pub boxes: BoundedVec<SessionAttachmentCoverBox, 1, { usize::MAX }>,
}

/// Preview a local file in a draft before a session exists. Never writes to the picked file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionAttachmentPreviewRequest {
    /// Only a caller on this machine can name a file on it.
    pub path: FilesystemPath,
    /// Start of a text or binary file window. Pictures and PDF previews always begin at zero.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub offset: Option<SafeInt<0>>,
    /// When present, return only the covered picture.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionAttachmentPreviewCover")]
    pub cover: Option<SessionAttachmentPreviewCover>,
}

/// An ordered part of a picture, or a single window of a file. An empty file sends one empty window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionAttachmentPreviewChunk {
    /// Media type of the pick.
    pub mime_type: NonEmptyText,
    /// Total preview bytes. A PDF sends only the first page's picture.
    pub size_bytes: SafeInt<0>,
    /// Identifies these bytes on a subsequent cover.
    pub digest: NonEmptyText,
    /// The oriented pixel dimensions, used to map a drag to the worker's coordinate system.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ArtifactPictureSize")]
    pub natural_size: Option<ArtifactPictureSize>,
    /// A PDF's page count when its first page was drawn.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub page_count: Option<SafeInt<1>>,
    /// The next bytes, starting at the end of the preceding part.
    pub bytes: Bytes<0, ARTIFACT_CHUNK_MAX_BYTES>,
}

methods! {
    /// The composer store's methods, each with its types.
    pub const SESSION_DRAFT_METHOD_DESCRIPTORS = [
        /// Saves the session's draft.
        SessionDraftUpdate = mutation "session.draft.update" {
            mutating: true,
            params: SessionDraftUpdateRequest,
            result: SessionDraftUpdateResponse,
            refusals: [SessionNotFound, SessionDraftRevisionStale],
        },
        /// Follows the session's draft.
        SessionDraftSubscribe = subscription "session.draft.subscribe" {
            mutating: false,
            params: SessionDraftSubscribeRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: HeldSessionDraft,
            refusals: [SessionNotFound],
        },
        /// Reads a local pick before the first send has created a session.
        SessionAttachmentPreview = subscription "session.attachment.preview" {
            mutating: false,
            params: SessionAttachmentPreviewRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: SessionAttachmentPreviewChunk,
            refusals: [SessionAttachmentRefused, ArtifactTooLarge, ArtifactIngestCapacityExhausted],
        },
        /// Stages files for the next message; each refused item rides in the reply.
        SessionAttachmentAdd = mutation "session.attachment.add" {
            mutating: true,
            params: SessionAttachmentAddRequest,
            result: SessionAttachmentAddResponse,
            refusals: [SessionNotFound],
        },
        /// Unstages one file.
        SessionAttachmentRemove = mutation "session.attachment.remove" {
            mutating: true,
            params: SessionAttachmentRemoveRequest,
            result: SessionAttachmentRemoveResponse,
            refusals: [SessionNotFound],
        },
        /// Covers parts of a staged picture.
        SessionAttachmentCover = mutation "session.attachment.cover" {
            mutating: true,
            params: SessionAttachmentCoverRequest,
            result: SessionAttachmentCoverResponse,
            refusals: [ArtifactNotFound, SessionNotFound, SessionAttachmentRefused,
                ArtifactTooLarge, ArtifactIngestCapacityExhausted],
        },
    ];
}

/// The module's TypeScript face.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "session/draft",
    doc: "The composer's daemon-held store for one session: the unsent draft with what rides with \
          its words, the staged files, covering part of a staged picture, and the refusals staging \
          can answer with.",
    definitions: &[
        Definition::read::<SessionDraftExtras>(),
        Definition::read::<SessionDraft>(),
        Definition::read::<SessionDraftUpdateRequest>(),
        Definition::read::<SessionDraftUpdateResponse>(),
        Definition::read::<SessionDraftSubscribeRequest>(),
        Definition::read::<HeldSessionDraft>(),
        Definition::read::<SessionAttachmentSummary>(),
        Definition::read::<SessionResourcePart>(),
        Definition::read::<SessionAttachmentItem>(),
        Definition::read::<SessionAttachmentAddRequest>(),
        Definition::read::<SessionAttachmentLimitReason>(),
        Definition::read::<SessionAttachmentRefusalCause>(),
        Definition::read::<SessionAttachmentRefusal>(),
        Definition::read::<StagedSessionAttachment>(),
        Definition::read::<SessionAttachmentAddResponse>(),
        Definition::read::<SessionAttachmentRemoveRequest>(),
        Definition::read::<SessionAttachmentRemoveResponse>(),
        Definition::read::<SessionAttachmentCoverBox>(),
        Definition::read::<SessionAttachmentCoverRequest>(),
        Definition::read::<SessionAttachmentCoverResponse>(),
        Definition::read::<SessionAttachmentPreviewCover>(),
        Definition::read::<SessionAttachmentPreviewRequest>(),
        Definition::read::<SessionAttachmentPreviewChunk>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&SESSION_DRAFT_METHOD_DESCRIPTORS],
};
