//! Undo: the dry run a person reads before anything moves, the undo itself (with edit and resend as
//! the same call), the event every undo settles with, and the list of a session's snapshots.
//!
//! An undo goes back to a stable point: one of the person's own messages, named by its cursor in
//! the session's history, or one of the session's snapshots. The conversation is cut with the
//! provider's own verb and the files are put back from the daemon's own checkpoints, so a dry run
//! and an undo name the same three choices: the conversation and the files, the conversation alone,
//! or the files alone. An undo can land in part; `restored: "nothing"` means both are as they were.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{IntoStaticStr, VariantArray};

use crate::agent::definition::binding::ProviderToken;
use crate::agent::tree::AgentTreeMember;
use crate::artifacts::attachment_reference::{AttachmentReferenceList, MessageAttachmentSummary};
use crate::command::{CommandOutputId, CommandPartyId};
use crate::free_form_string::FilesystemPath;
use crate::jsonrpc::refusal::RefusalCode;
use crate::method::KeyedRequest;
use crate::method::methods;
use crate::provider::tool_call::ToolCallId;
use crate::release_manifest::Sha256Hex;
use crate::run::control::{AgentRunRecoveryPreviewRequest, RunRecoveryUndo};
use crate::run::id::RunId;
use crate::run::queue::{
    MessageText, QueueItemId, QueuedSkillPick, SessionMention, add_words_or_a_file_rule,
    check_words_or_a_file,
};
use crate::session::event_cursor::EventCursor;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::id::ClientUuid;
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::text::{NonEmptyText, branded_text};

ts_constants! {
    /// The explanation beside each file left in place by a fork or restore.
    SESSION_RESTORE_SKIP_LABELS = SessionRestoreSkipReason::VARIANTS.iter()
        .map(|&reason| (<&str>::from(reason), reason.label()))
        .collect::<std::collections::BTreeMap<_, _>>();
}

/// The longest snapshot id the daemon accepts, in code points.
pub const SNAPSHOT_ID_MAX_LEN: usize = 256;

branded_text! {
    /// The daemon-minted id of one of a session's snapshots. Opaque to every client.
    pub struct SnapshotId(1..=SNAPSHOT_ID_MAX_LEN);
}

/// Asks for a session's snapshots. A chat session has none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionSnapshotListRequest {
    /// The session.
    pub session_id: SessionId,
}

/// One snapshot: its id, the name the inspector shows (`Before <turn>`), and when it was taken.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionSnapshotSummary {
    /// The snapshot.
    pub snapshot_id: SnapshotId,
    /// The name the inspector shows.
    pub name: NonEmptyText,
    /// When it was taken.
    #[garde(dive)]
    pub created_at: WireInstant,
}

/// A session's snapshots.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionSnapshotListResponse {
    /// The snapshots.
    #[garde(dive)]
    pub snapshots: Vec<SessionSnapshotSummary>,
}

/// The point an undo goes back to: before one of the person's messages, or a snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SessionRestoreTarget {
    /// Before one of the person's messages.
    Message {
        /// The message's cursor in the session's history.
        anchor_cursor: EventCursor,
    },
    /// After the turn the named message opened.
    AfterTurn {
        /// The opening message's cursor in the session's history.
        anchor_cursor: EventCursor,
    },
    /// Before bringing a cloud task's changes back into the working folder.
    BringBack {
        /// The checkpoint taken before applying the changes.
        snapshot_id: SnapshotId,
    },
    /// A snapshot.
    Snapshot {
        /// The snapshot.
        snapshot_id: SnapshotId,
    },
}

/// What an undo is asked to put back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionRestoreScope {
    /// The conversation and the files.
    ConversationAndFiles,
    /// The conversation alone.
    Conversation,
    /// The files alone.
    Files,
}

/// One part an undo puts back on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionRestorePart {
    /// The conversation.
    Conversation,
    /// The files.
    Files,
}

/// What a finished undo put back: a scope, or nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionRestoredScope {
    /// The conversation and the files.
    ConversationAndFiles,
    /// The conversation alone.
    Conversation,
    /// The files alone.
    Files,
    /// Neither: both are as they were.
    Nothing,
}

impl SessionRestoredScope {
    /// Whether the scope holds the conversation.
    pub const fn has_conversation(self) -> bool {
        matches!(self, Self::ConversationAndFiles | Self::Conversation)
    }

    /// Whether the scope holds the files.
    pub const fn has_files(self) -> bool {
        matches!(self, Self::ConversationAndFiles | Self::Files)
    }
}

impl From<SessionRestoreScope> for SessionRestoredScope {
    fn from(scope: SessionRestoreScope) -> Self {
        match scope {
            SessionRestoreScope::ConversationAndFiles => Self::ConversationAndFiles,
            SessionRestoreScope::Conversation => Self::Conversation,
            SessionRestoreScope::Files => Self::Files,
        }
    }
}

/// Why a file is skipped rather than put back.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
    IntoStaticStr,
    VariantArray,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum SessionRestoreSkipReason {
    /// The path is a symbolic link.
    SymbolicLink,
    /// The path is a hard link.
    HardLink,
    /// The path is not a plain file.
    NotARegularFile,
    /// The folder that held it moved.
    DirectoryMoved,
    /// A file over 10 MiB a command changed, on a disk that cannot clone it, so no copy was kept.
    TooLarge,
    /// A file over 10 MiB a command changed, whose checkout is its volume's top, so no place on
    /// that volume could hold its clone.
    NoPlaceOnVolume,
    /// A command that moved the branch changed it; putting it back would turn the branch's commits
    /// into uncommitted reversals.
    BranchMovedByCommand,
    /// Another session changed this file and the person left it out of the restore.
    AlsoChanged,
    /// The checkout no longer matches the file this work left behind or could not be verified.
    ChangedSinceCapture,
    /// Git still has unresolved merge stages for this path.
    Unmerged,
}

impl SessionRestoreSkipReason {
    /// Why the restore or fork left this file alone.
    pub const fn label(self) -> &'static str {
        match self {
            Self::SymbolicLink => "symbolic link",
            Self::HardLink => "hard link",
            Self::NotARegularFile => "not a regular file",
            Self::DirectoryMoved => "folder moved",
            Self::TooLarge => "too large to keep",
            Self::NoPlaceOnVolume => "no storage location outside the checkout on this volume",
            Self::BranchMovedByCommand => "a Git command moved the branch",
            Self::AlsoChanged => "also changed by another session",
            Self::ChangedSinceCapture => "changed since capture or couldn’t be verified",
            Self::Unmerged => "unresolved merge conflict",
        }
    }
}

/// A file an undo leaves as it is, and why. A skip is always named and never stops the undo.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRestoreSkippedFile {
    /// The file.
    pub path: FilesystemPath,
    /// Why it is skipped.
    pub reason: SessionRestoreSkipReason,
}

/// Paths another session working in the same folder also changed since the point.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRestoreAlsoChanged {
    /// The other session.
    pub session_id: SessionId,
    /// The paths it changed.
    pub paths: Vec<FilesystemPath>,
}

/// What an undo stops, each started after its point and still running, with the lead's own live
/// turn where a restore of the files alone ends it: the dry run names them, and the undo is sent
/// back the ones the person agreed to stop.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRestoreStops {
    /// One live output ID per command the person agreed to stop.
    pub command_output_ids: Vec<CommandOutputId>,
    /// The commands whose wrapper started after the point and whose command the provider has not
    /// named yet, each by its wrapper's admission.
    pub unnamed_command_wrappers: Vec<CommandPartyId>,
    /// The running agents.
    pub agents: Vec<AgentTreeMember>,
    /// The lead run whose live turn a restore of the files alone ends, counted with the agents.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RunId")]
    pub lead_run_id: Option<RunId>,
}

/// Asks what an undo would do, and changes nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionRestorePreviewRequest {
    /// The session.
    pub session_id: SessionId,
    /// The point to go back to.
    pub target: SessionRestoreTarget,
    /// What to put back.
    pub scope: SessionRestoreScope,
}

/// An action whose changes the checkpoint store could not establish.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SessionRestoreUncoveredWork {
    /// A command whose window did not capture its changes.
    Command {
        /// The command as run.
        command: String,
        /// The tool call where a provider named it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ToolCallId")]
        tool_call_id: Option<ToolCallId>,
    },
    /// An edit whose original file was not copied.
    Edit {
        /// The affected path.
        path: FilesystemPath,
        /// The file change item or tool call, when the provider supplied an ID.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ToolCallId")]
        tool_call_id: Option<ToolCallId>,
    },
    /// A turn end whose capture the service lacks or could not check.
    Turn {
        /// The run whose turn this was.
        run_id: RunId,
        /// Its turn number on the run.
        turn_number: SafeInt<1>,
        /// The prompt that opened this turn.
        opening_words: String,
        /// The former working folder when the turn stayed behind on a move.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FilesystemPath")]
        left_in: Option<FilesystemPath>,
        /// Whether the capture could not be checked, so its absence is uncertain.
        unchecked: bool,
    },
    /// A command whose window could not be recorded at all.
    UnrecordedCommand {},
}

/// What an undo would do. `fileCount` and `lineCount` are the files it would put back and the
/// lines across them; `stops` names the agents and commands started after the point that are still
/// running, which the undo stops first. `ignoredFolders` and `commandsRanAfterPoint` feed the
/// notice shown whenever a command ran after the point; `alsoChangedBy` names the paths another
/// session changed since the point.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionRestorePreviewResponse {
    /// The files it would put back.
    pub file_count: SafeInt<0>,
    /// The lines across them.
    pub line_count: SafeInt<0>,
    /// The files it would skip.
    pub skipped: Vec<SessionRestoreSkippedFile>,
    /// The agents and commands started after the point that are still running, and the lead's
    /// live turn where a restore of the files alone ends it.
    pub stops: SessionRestoreStops,
    /// Whether stopped agents will be unable to resume once the conversation is cut.
    pub cannot_resume: bool,
    /// The folders the project ignores, never put back.
    pub ignored_folders: Vec<FilesystemPath>,
    /// Whether a command ran after the point.
    pub commands_ran_after_point: bool,
    /// The paths other sessions changed since the point.
    pub also_changed_by: Vec<SessionRestoreAlsoChanged>,
    /// The previewed versions of shared files and provider-only changes, echoed on restore.
    pub compared_files: Vec<Sha256Hex>,
    /// The person's messages that undo together with the target because they reached the
    /// provider together, from the group's first, in send order, which the ask counts; empty
    /// where the undo goes back to the target alone.
    pub undone_together: Vec<QueueItemId>,
    /// The number of messages the cut takes, including those past the pressed group.
    pub undone_message_count: SafeInt<0>,
    /// The original pressed message, for an edit before resending.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionRestoreResend")]
    #[garde(dive)]
    pub pressed_message: Option<SessionRestoreResend>,
    /// The pressed message's files in staging order.
    pub pressed_files: Vec<MessageAttachmentSummary>,
    /// Words at the opening when a cut reaches past the pressed message.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub opening_words: Option<String>,
    /// Edits, commands and turn ends with no confirmed capture.
    pub uncovered_work: Vec<SessionRestoreUncoveredWork>,
}

impl Default for SessionRestorePreviewResponse {
    fn default() -> Self {
        Self {
            file_count: SafeInt::ZERO,
            line_count: SafeInt::ZERO,
            stops: SessionRestoreStops::default(),
            cannot_resume: false,
            skipped: Vec::new(),
            ignored_folders: Vec::new(),
            commands_ran_after_point: false,
            also_changed_by: Vec::new(),
            compared_files: Vec::new(),
            uncovered_work: Vec::new(),
            pressed_message: None,
            pressed_files: Vec::new(),
            undone_message_count: SafeInt::ZERO,
            undone_together: Vec::new(),
            opening_words: None,
        }
    }
}

/// The edited message an edit and resend sends once the undo has applied, with its files, the
/// skills picked for it and the output-speed level its turn alone runs at, as a send carries them;
/// like a send, it holds words or at least one file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|resend: &Self, (): &()| {
    check_words_or_a_file(&resend.content, resend.attachments.as_ref())
}))]
#[schemars(transform = add_words_or_a_file_rule)]
pub struct SessionRestoreResend {
    /// The exact session names and identities chosen with these words.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<SessionMention>,
    /// Relative paths picked in the text, for display only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_mentions: Vec<FilesystemPath>,
    /// The edited message's words; blank only where `attachments` holds a file.
    pub content: MessageText,
    /// Its files, where it has any.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AttachmentReferenceList")]
    pub attachments: Option<AttachmentReferenceList>,
    /// Each skill picked for it, in the order picked.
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
}

/// Undoes to a point, and with `resend` sends an edited message from there in the same call.
/// `clientIdempotencyKey` is unique within the session, so a retried undo never cuts twice.
/// `includeAlsoChanged` names just the other sessions and paths approved in the preview.
/// `resend` goes only with the conversation and the files together; a narrower scope is refused.
/// `stops` names what the person agreed the undo stops; when more runs now, nothing moves and the
/// undo answers what it would stop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[schemars(extend(
    "if" = { "properties": { "resend": true }, "required": ["resend"] },
    "then" = { "properties": { "scope": { "const": "conversationAndFiles" } } },
))]
pub struct SessionRestoreRequest {
    /// The session.
    pub session_id: SessionId,
    /// The point to go back to.
    pub target: SessionRestoreTarget,
    /// What to put back.
    pub scope: SessionRestoreScope,
    /// The client's key for this undo.
    pub client_idempotency_key: ClientUuid,
    /// Other sessions' changes to include. A new path or session still stays untouched.
    pub include_also_changed: Vec<SessionRestoreAlsoChanged>,
    /// Only the versions shown at preview may replace shared or provider-only work.
    pub compared_files: Vec<Sha256Hex>,
    /// The commands and agents the person agreed the undo stops, as the dry run named them.
    pub stops: SessionRestoreStops,
    /// The person agreed to restart with these stops after the driver offered it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "bool")]
    pub restart_agreed: Option<bool>,
    /// The edited message to send once the undo has applied.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionRestoreResend")]
    #[garde(dive, custom(|resend: &Option<SessionRestoreResend>, (): &()| {
        if resend.is_none() || self.scope == SessionRestoreScope::ConversationAndFiles {
            Ok(())
        } else {
            Err(garde::Error::new(
                "an edit and resend puts back the conversation and the files together",
            ))
        }
    }))]
    pub resend: Option<SessionRestoreResend>,
}

impl KeyedRequest for SessionRestoreRequest {}

/// Why one part did not go back, an undo's asked-for part or the conversation a turn too long
/// for the context window was to be cut out of: the provider's own words where it gave them,
/// else the daemon's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRestoreFailure {
    /// The refusal code, for choosing the line the caller shows.
    #[schemars(with = "String")]
    pub code: RefusalCode,
    /// The reason.
    pub reason: NonEmptyText,
}

/// The daemon's unresolved reasons, including a partial file restore and a failed resend.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRestoreFailures {
    /// Why the conversation did not go back.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionRestoreFailure")]
    pub conversation: Option<SessionRestoreFailure>,
    /// Why some or all files did not go back, even when a file outcome is present.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionRestoreFailure")]
    pub files: Option<SessionRestoreFailure>,
    /// Why the edited message could not be sent after a cut.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionRestoreFailure")]
    pub resend: Option<SessionRestoreFailure>,
}

/// Once the service takes an edit, only the service can send it or return it to the draft.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionRestoreResendState {
    /// The edit was saved in the session draft.
    Returned,
    /// The original resend was accepted.
    Sent,
}

/// What the files part of an undo actually did: the files it put back, the lines across them, and
/// every file it skipped with the reason. These are the undo's own figures, not the dry run's,
/// because the folder can change between the two.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRestoreFileOutcome {
    /// The files put back.
    pub restored_file_count: SafeInt<0>,
    /// The lines across them.
    pub restored_line_count: SafeInt<0>,
    /// The files skipped.
    pub skipped: Vec<SessionRestoreSkippedFile>,
}

/// A file outcome includes verified partial results. A failure can accompany those figures.
fn require_every_part_accounted(
    requested: SessionRestoreScope,
    restored: SessionRestoredScope,
    files: Option<&SessionRestoreFileOutcome>,
    failures: Option<&SessionRestoreFailures>,
) -> garde::Result {
    if files.is_some() != restored.has_files() {
        return Err(garde::Error::new(
            "the files outcome is present exactly when a files result was recorded",
        ));
    }
    let requested = SessionRestoredScope::from(requested);
    let is_conversation_accounted = !requested.has_conversation()
        || restored.has_conversation()
        || failures.is_some_and(|failures| failures.conversation.is_some());
    let is_files_accounted = !requested.has_files()
        || restored.has_files()
        || failures.is_some_and(|failures| failures.files.is_some());
    if is_conversation_accounted && is_files_accounted {
        Ok(())
    } else {
        Err(garde::Error::new(
            "every asked-for part that did not go back carries the daemon's reason",
        ))
    }
}

/// The combined result of a restore and any resend, or a request for further consent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "outcome",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
#[garde(custom(|result: &Self, (): &()| result.accounts_for_every_part()))]
pub enum SessionRestoreOutcome {
    /// A finished undo. Read the file figures and failures together for a partial restore.
    #[schemars(extend("allOf" = [
        {
            "if": { "properties": { "restored": { "enum": ["conversationAndFiles", "files"] } } },
            "then": { "properties": { "files": true }, "required": ["files"] },
            "else": { "not": { "required": ["files"] } },
        },
        {
            "if": {
                "properties": {
                    "requested": { "enum": ["conversationAndFiles", "conversation"] },
                    "restored": { "enum": ["files", "nothing"] },
                },
            },
            "then": {
                "required": ["failures"],
                "properties": {
                    "failures": {
                        "type": "object",
                        "properties": { "conversation": true },
                        "required": ["conversation"],
                    },
                },
            },
        },
        {
            "if": {
                "properties": {
                    "requested": { "enum": ["conversationAndFiles", "files"] },
                    "restored": { "enum": ["conversation", "nothing"] },
                },
            },
            "then": {
                "required": ["failures"],
                "properties": {
                    "failures": {
                        "type": "object",
                        "properties": { "files": true },
                        "required": ["files"],
                    },
                },
            },
        },
    ]))]
    RestoreFinished {
        /// The pressed message and its group in send order, empty when the conversation stayed.
        #[garde(dive)]
        draft: Vec<SessionRestoreResend>,
        /// The files of the draft messages, in message and staging order.
        draft_files: Vec<MessageAttachmentSummary>,
        /// What was asked.
        requested: SessionRestoreScope,
        /// What went back.
        restored: SessionRestoredScope,
        /// What the files part did, including verified replacements and skipped paths.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SessionRestoreFileOutcome")]
        files: Option<SessionRestoreFileOutcome>,
        /// The daemon's reason for each asked-for part that did not go back.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SessionRestoreFailures")]
        failures: Option<SessionRestoreFailures>,
        /// Where the submitted edit went. Absent if the service never took it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SessionRestoreResendState")]
        resend: Option<SessionRestoreResendState>,
    },
    /// An in-place cut was refused. A restart needs consent for every affected command and agent.
    RestartRequired {
        /// Whether the refusal left an earlier cut unconfirmed.
        interrupted: bool,
        /// The full set of running work, including work started before the undo point.
        stops: SessionRestoreStops,
    },
    /// An undo that moved nothing because more started after its point than the person agreed to
    /// stop, with what it would stop now, for the person to agree to again.
    StopsChanged {
        /// What the undo would stop now.
        stops: SessionRestoreStops,
    },
}

impl SessionRestoreOutcome {
    /// Consent requests have no finished result yet.
    fn accounts_for_every_part(&self) -> garde::Result {
        match self {
            Self::RestoreFinished {
                requested,
                restored,
                files,
                failures,
                ..
            } => require_every_part_accounted(
                *requested,
                *restored,
                files.as_ref(),
                failures.as_ref(),
            ),
            Self::RestartRequired { .. } | Self::StopsChanged { .. } => Ok(()),
        }
    }
}

/// Identify the original undo without answering a question or submitting work again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum SessionRestoreReceiptRequest {
    /// A restore submitted directly from the session.
    Restore {
        /// The exact request, including its original idempotency key.
        #[garde(dive)]
        request: Box<SessionRestoreRequest>,
    },
    /// A restore submitted as the answer to a run recovery question.
    Recovery {
        /// The original run and question, even after the question closes.
        #[garde(dive)]
        question: AgentRunRecoveryPreviewRequest,
        /// The consent that accompanied this answer.
        undo: RunRecoveryUndo,
    },
}

/// A read of the original request after losing its reply. Only the service resumes work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum SessionRestoreReceiptResponse {
    /// No matching undo was accepted.
    Absent {},
    /// The service owns the accepted request, including any submitted edit.
    Pending {},
    /// The service settled every part of the request.
    Finished {
        /// The saved outcome, including any unresolved failures.
        #[garde(dive)]
        result: Box<SessionRestoreOutcome>,
    },
}

/// The payload of `session.restore.completed`: one stored record per undo, carrying its result. The
/// conversation cut is also recorded by the run's own rolled-back event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionRestoreCompletedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The point the undo went back to.
    pub target: SessionRestoreTarget,
    /// The name the inspector shows at this point, including its opening words.
    pub snapshot_name: NonEmptyText,
    /// What it reported.
    #[garde(dive)]
    pub result: SessionRestoreOutcome,
}

methods! {
    /// The undo methods, each with its types.
    pub const SESSION_RESTORE_METHOD_DESCRIPTORS = [
        /// Says what an undo would do, changing nothing.
        SessionRestorePreview = query "session.restore.preview" {
            mutating: false,
            params: SessionRestorePreviewRequest,
            result: SessionRestorePreviewResponse,
            refusals: [
                SessionNotFound,
                SessionEventCursorUnresolvable,
                SessionCheckpointSuperseded,
                SessionCheckpointNotFound,
                SessionCheckpointDamaged,
                SessionRestoreFailed,
            ],
        },
        /// Undoes to a point, with an optional edit and resend.
        SessionRestore = mutation "session.restore" {
            mutating: true,
            params: SessionRestoreRequest,
            result: SessionRestoreOutcome,
            refusals: [
                SessionRestoreMessageMissing,
                SessionRestoreFileGone,
                SessionNotFound,
                SessionEventCursorUnresolvable,
                SessionCheckpointSuperseded,
                SessionCheckpointNotFound,
                SessionCheckpointDamaged,
                SessionRestoreFailed,
            ],
        },
        /// Reads a matching restore without repeating the cut, file changes or resend.
        SessionRestoreReceipt = query "session.restore.receipt" {
            mutating: false,
            params: SessionRestoreReceiptRequest,
            result: SessionRestoreReceiptResponse,
            refusals: [SessionNotFound, SessionRestoreFailed],
        },
        /// Lists a session's snapshots.
        SessionSnapshotList = query "session.snapshot.list" {
            mutating: false,
            params: SessionSnapshotListRequest,
            result: SessionSnapshotListResponse,
            refusals: [SessionNotFound],
        },
    ];
}

/// The module's TypeScript face.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "session/restore",
    doc: "Undo: the dry run, the undo itself with edit and resend, the event every undo settles \
          with, and the list of a session's snapshots.",
    definitions: &[
        Definition::read::<SnapshotId>(),
        Definition::read::<SessionSnapshotListRequest>(),
        Definition::read::<SessionSnapshotSummary>(),
        Definition::read::<SessionSnapshotListResponse>(),
        Definition::read::<SessionRestoreTarget>(),
        Definition::read::<SessionRestoreScope>(),
        Definition::read::<SessionRestorePart>(),
        Definition::read::<SessionRestoredScope>(),
        Definition::read::<SessionRestoreSkipReason>(),
        Definition::read::<SessionRestoreSkippedFile>(),
        Definition::read::<SessionRestoreAlsoChanged>(),
        Definition::read::<SessionRestoreStops>(),
        Definition::read::<SessionRestorePreviewRequest>(),
        Definition::read::<SessionRestoreUncoveredWork>(),
        Definition::read::<SessionRestorePreviewResponse>(),
        Definition::read::<SessionRestoreResend>(),
        Definition::read::<SessionRestoreRequest>(),
        Definition::read::<SessionRestoreFailure>(),
        Definition::read::<SessionRestoreFailures>(),
        Definition::read::<SessionRestoreResendState>(),
        Definition::read::<SessionRestoreFileOutcome>(),
        Definition::read::<SessionRestoreOutcome>(),
        Definition::read::<SessionRestoreReceiptRequest>(),
        Definition::read::<SessionRestoreReceiptResponse>(),
        Definition::read::<SessionRestoreCompletedPayload>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&SESSION_RESTORE_METHOD_DESCRIPTORS],
};
