//! The `workflow.*` methods over definitions: create, read, list, update, delete, export and
//! import, and the one method table for every definition method, the builder's settings, drafts and
//! webhook and the version reads among them.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::free_form_string::FilesystemPath;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::provider::id::ProviderId;
use crate::session::controls::methods::PermissionLevel;
use crate::session::id::SessionId;
use crate::tag::TagList;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::record::Record;
use crate::wire::text::{NonEmptyText, branded_text};
use crate::wire::{Never, True};
use crate::workflow::definition::builder::{
    NewWorkflowDraft, SavedWorkflowDraft, WorkflowBackgroundBrowser,
    WorkflowBackgroundBrowserUpdateRequest, WorkflowBackgroundBrowserUpdateResponse,
    WorkflowDefinitionSettingResponse, WorkflowDraftReadRequest, WorkflowDraftReadResponse,
    WorkflowDraftUpdateRequest, WorkflowDraftUpdateResponse, WorkflowEnabledUpdateRequest,
    WorkflowEnabledUpdateResponse, WorkflowExpressionPreviewRequest,
    WorkflowExpressionPreviewResponse, WorkflowLayoutUpdateRequest,
    WorkflowPermissionLevelUpdateRequest, WorkflowPermissionLevelUpdateResponse,
    WorkflowPinDataUpdateRequest, WorkflowPinDataUpdateResponse, WorkflowProviderUpdateRequest,
    WorkflowProviderUpdateResponse, WorkflowTagsUpdateRequest, WorkflowWebhookLastFire,
    WorkflowWebhookListenerReadRequest, WorkflowWebhookListenerReadResponse,
    WorkflowWebhookTokenRotateRequest, WorkflowWebhookTokenRotateResponse,
};
use crate::workflow::definition::document::{
    WorkflowContentHash, WorkflowDefinitionId, WorkflowDocument, WorkflowNodeKindId,
    WorkflowVersionId,
};
use crate::workflow::definition::item::WorkflowPinnedItem;
use crate::workflow::definition::versions::{
    WorkflowCodePackageWarning, WorkflowVersionDiffReadRequest, WorkflowVersionDiffReadResponse,
    WorkflowVersionListRequest, WorkflowVersionListResponse, WorkflowVersionReadRequest,
    WorkflowVersionReadResponse,
};
use crate::workflow::run::id::WorkflowRunId;
use crate::workflow::run::status::WorkflowRunStatus;
use crate::workflow::run::trigger::WorkflowMissedFire;

/// A control pressed from a session. Only an accepted command posts a notice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowCommandExecuteRequest {
    /// The session to receive the confirmation.
    pub session_id: SessionId,
    /// The action and its resolved target.
    pub command: WorkflowCommand,
}

/// A workflow control whose refusal returns to the initiating composer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkflowCommand {
    /// Arm or disarm the workflow.
    Enabled {
        /// The definition.
        definition_id: WorkflowDefinitionId,
        /// Whether to arm the triggers.
        enabled: bool,
    },
    /// Save a new version of the schedule and set its enabled state.
    Schedule {
        /// The definition.
        definition_id: WorkflowDefinitionId,
        /// The version read before making this change.
        expected_version_number: SafeInt<1>,
        /// A cron expression, an interval or off.
        expression: NonEmptyText,
    },
    /// Cancel a run.
    Cancel {
        /// The run.
        workflow_run_id: WorkflowRunId,
    },
    /// Resume a run on its current version.
    Resume {
        /// The run.
        workflow_run_id: WorkflowRunId,
    },
}

/// The reason a schedule command could not apply its trigger change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum WorkflowScheduleRefusalReason {
    /// The selected workflow uses a different trigger.
    MissingTrigger,
    /// The interval does not have a whole count and a supported unit.
    InvalidInterval,
    /// The cron expression has no time zone.
    MissingTimeZone,
    /// The scheduler could not calculate a fire time.
    InvalidSchedule,
    /// The new version was saved but the trigger change was refused.
    SavedButNotApplied,
}

// workflow.definition.create

/// Where a create comes from, tagged on `kind`: a Save of the editor's new workflow, which clears
/// the new-workflow draft in the same write; a file import; or a Duplicate of a saved version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkflowCreateOrigin {
    /// A Save of the editor's new workflow; the create clears the new-workflow draft.
    NewWorkflowDraft {},
    /// A file import; the create clears no draft.
    FileImport {},
    /// A Duplicate, which clears no draft. The daemon names the copy the first free `<name> copy`,
    /// `<name> copy 2` and on after the document's name, and its first version keeps the copied
    /// version's package locks for unchanged programs. A version outside the library is refused
    /// `workflow.version.notFound`.
    Duplicate {
        /// The version copied; the document is that version's, under its own name.
        copied_version_id: WorkflowVersionId,
    },
}

/// The `workflow.definition.create` input, which saving a new workflow, duplicating one and
/// importing a file all send, told apart by `origin`. A name another workflow holds, compared
/// ignoring case, is refused with `workflow.definition.refused`, finding `nameTaken`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowDefinitionCreateRequest {
    /// The document.
    #[garde(dive)]
    pub document: WorkflowDocument,
    /// Where the create comes from.
    pub origin: WorkflowCreateOrigin,
    /// For a new workflow, the exact draft to clear. Omitting it requires no draft.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "NewWorkflowDraft")]
    #[garde(dive)]
    pub expected_draft: Option<Box<NewWorkflowDraft>>,
}

/// The `workflow.definition.create` result: the new definition and its first version, with what a
/// caller needs to pin or start that version without a second read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowDefinitionCreateResponse {
    /// The new workflow.
    pub definition_id: WorkflowDefinitionId,
    /// Its first version's number.
    pub version_number: SafeInt<1>,
    /// The hash of that version's hashed body.
    pub content_hash: WorkflowContentHash,
    /// That version's id, the one a run start takes.
    pub workflow_version_id: WorkflowVersionId,
    /// Each Code step without a package lock and why. Empty when all packages are locked.
    pub package_warnings: Vec<WorkflowCodePackageWarning>,
    /// When it was saved.
    #[garde(dive)]
    pub created_at: WireInstant,
}

// workflow.definition.read

/// The `workflow.definition.read` input: one definition, at `version` when given and at its latest
/// version otherwise. A deleted definition still reads; only one never created is refused
/// `workflow.definition.notFound`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowDefinitionReadRequest {
    /// The workflow.
    pub definition_id: WorkflowDefinitionId,
    /// The version's number; absent for the latest.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub version: Option<SafeInt<1>>,
}

/// Declares an arm of [`WorkflowDefinitionReadResponse`]: the members a definition read carries
/// whatever its webhook token, spelled here once, then the arm's token dates.
macro_rules! workflow_definition_read {
    ($(
        $(#[doc = $doc:literal])+
        pub struct $name:ident { $($token_dates:tt)* }
    )+) => {$(
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        #[garde(allow_unvalidated)]
        pub struct $name {
            /// The workflow.
            pub id: WorkflowDefinitionId,
            /// Its name in this version.
            pub name: NonEmptyText,
            /// The version read's number.
            pub version_number: SafeInt<1>,
            /// The version read's id, the one a run start takes.
            pub workflow_version_id: WorkflowVersionId,
            /// The hash of that version's hashed body.
            pub content_hash: WorkflowContentHash,
            /// That version's document.
            #[garde(dive)]
            pub document: WorkflowDocument,
            /// The Code steps without package locks and why.
            pub package_warnings: Vec<WorkflowCodePackageWarning>,
            /// The workflow's own level, which every run of it uses and the builder's level pill
            /// reads.
            pub permission_level: PermissionLevel,
            /// The browser the workflow's runs use in the background, which the builder's browser
            /// pill reads; a new workflow reads `settingsDefault`.
            pub background_browser: WorkflowBackgroundBrowser,
            /// The provider whose sandbox and shell the workflow's command steps run in; absent
            /// until one is chosen.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "ProviderId")]
            pub provider: Option<ProviderId>,
            /// When the workflow was made.
            #[garde(dive)]
            pub created_at: WireInstant,
            /// The latest saved webhook's last call. Absent on historical versions.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "WorkflowWebhookLastFire")]
            #[garde(dive)]
            pub webhook_last_fire: Option<WorkflowWebhookLastFire>,
            /// When the workflow was deleted, absent while it is not. A deleted workflow still
            /// reads, so a run filter can name it; the builder opens no deleted workflow.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "WireInstant")]
            #[garde(dive)]
            pub deleted_at: Option<WireInstant>,
            $($token_dates)*
        }
    )+};
}

workflow_definition_read! {
    /// The latest saved webhook has a token. The read carries its dates.
    pub struct WorkflowDefinitionReadWithWebhookToken {
        /// When the webhook token was made.
        #[garde(dive)]
        pub webhook_token_created_at: WireInstant,
        /// The last authentication with this token. Absent until its first use.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WireInstant")]
        #[garde(dive)]
        pub webhook_token_last_used_at: Option<WireInstant>,
    }

    /// A historical version or a current workflow without a webhook token.
    pub struct WorkflowDefinitionReadWithoutWebhookToken {
        /// Absent on this read.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub webhook_token_created_at: Option<Never>,
        /// Absent on this read.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub webhook_token_last_used_at: Option<Never>,
    }
}

/// The `workflow.definition.read` result. Only the latest version includes live pins and tags.
/// Older documents retain their saved name and layout. Only the token's hash is kept, so the
/// reply carries its dates and the last fire's outcome, never the token itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
#[garde(allow_unvalidated)]
pub enum WorkflowDefinitionReadResponse {
    /// The workflow holds a webhook token.
    WithWebhookToken(#[garde(dive)] WorkflowDefinitionReadWithWebhookToken),
    /// Only the latest version of a webhook can carry token dates.
    WithoutWebhookToken(#[garde(dive)] WorkflowDefinitionReadWithoutWebhookToken),
}

// workflow.definition.list

/// The longest `workflow.definition.list` cursor accepted; a guard against pathological lengths.
const WORKFLOW_DEFINITION_LIST_CURSOR_MAX_LEN: usize = 256;

branded_text! {
    /// Where the next `workflow.definition.list` page starts, written by the daemon and passed back
    /// unchanged. One the daemon did not write is refused as `workflow.cursorUnresolvable`.
    pub struct WorkflowDefinitionListCursor(1..=WORKFLOW_DEFINITION_LIST_CURSOR_MAX_LEN);
}

/// The `workflow.definition.list` input: one page of every saved workflow on this machine. The
/// `workflow_list` agent tool takes it as its input, so each member's description is text a model
/// reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowDefinitionListRequest {
    /// The most workflows on one page.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>", description = "The most workflows to return.")]
    pub limit: Option<SafeInt<1>>,
    /// Continue from this cursor.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(
        with = "WorkflowDefinitionListCursor",
        description = "The cursor a previous call returned, to read the next page."
    )]
    pub cursor: Option<WorkflowDefinitionListCursor>,
}

/// A workflow's last run: its status and start.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowDefinitionLastRun {
    /// The run.
    pub workflow_run_id: WorkflowRunId,
    /// Its status.
    pub status: WorkflowRunStatus,
    /// When it started.
    #[garde(dive)]
    pub started_at: WireInstant,
}

/// A workflow's schedule in words, with its next fire computed in the schedule trigger's own time
/// zone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowDefinitionSchedule {
    /// The schedule's expression.
    pub expression: NonEmptyText,
    /// The time zone it fires in.
    pub time_zone: NonEmptyText,
    /// The next fire; absent while the workflow is off.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WireInstant")]
    #[garde(dive)]
    pub next_fire_at: Option<WireInstant>,
}

/// A fire the trigger's overlap choice skipped because a run was still going, with that run's
/// start; a skipped fire is never a run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowSkippedFire {
    /// The occurrence that was skipped.
    #[garde(dive)]
    pub scheduled_at: WireInstant,
    /// When the run still going had started.
    #[garde(dive)]
    pub running_since: WireInstant,
}

/// One definition in a list, with what a catalog row shows beside the name, so the table needs no
/// second read per row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowDefinitionSummary {
    /// The workflow.
    pub id: WorkflowDefinitionId,
    /// Its name.
    pub name: NonEmptyText,
    /// The latest version's number, which a version read addresses; passed through beside
    /// `latestWorkflowVersionId`, never derived from it.
    pub latest_version_number: SafeInt<1>,
    /// The latest version's id, which a run start takes.
    pub latest_workflow_version_id: WorkflowVersionId,
    /// The hash of the latest version's hashed body.
    pub content_hash: WorkflowContentHash,
    /// The kind of the document's one trigger.
    pub trigger_kind: WorkflowNodeKindId,
    /// The chat trigger's literal argument hint for name completion.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "NonEmptyText")]
    pub argument_hint: Option<NonEmptyText>,
    /// The most recently started run, absent where the workflow never ran.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorkflowDefinitionLastRun")]
    #[garde(dive)]
    pub last_run: Option<WorkflowDefinitionLastRun>,
    /// Whether the most recently finished run failed. False if no run has finished.
    pub last_terminal_run_failed: bool,
    /// The schedule; absent where the workflow declares none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorkflowDefinitionSchedule")]
    #[garde(dive)]
    pub schedule: Option<WorkflowDefinitionSchedule>,
    /// How the schedule handled the last occurrence missed while the service was down.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorkflowMissedFire")]
    #[garde(dive)]
    pub last_missed_fire: Option<WorkflowMissedFire>,
    /// The last fire the trigger's overlap choice skipped.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorkflowSkippedFire")]
    #[garde(dive)]
    pub last_skipped_fire: Option<WorkflowSkippedFire>,
    /// Whether the workflow's triggers are armed: the toggle's own truth, so the row reverts
    /// visibly when the daemon refuses rather than holding an optimistic value.
    pub enabled: bool,
    /// The workflow's tags.
    #[garde(dive)]
    pub tags: TagList,
    /// How many runs it has.
    pub run_count: SafeInt<0>,
    /// When it was made.
    #[garde(dive)]
    pub created_at: WireInstant,
    /// When it last changed.
    #[garde(dive)]
    pub updated_at: WireInstant,
}

/// The `workflow.definition.list` result: one page of definitions, each listed once across pages.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowDefinitionListResponse {
    /// The page.
    #[garde(dive)]
    pub definitions: Vec<WorkflowDefinitionSummary>,
    /// Where the next page starts; absent on the last.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorkflowDefinitionListCursor")]
    pub next_cursor: Option<WorkflowDefinitionListCursor>,
}

// workflow.definition.update and workflow.definition.delete

/// What the builder is saving. Other clients send complete documents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum WorkflowBuilderSave {
    /// Merge draft pin edits with current pins and consume the draft.
    Draft,
    /// Retry the saved version's package locks without applying any pending edits.
    RetryPackages,
}

/// The `workflow.definition.update` input (Save, Restore, a schedule change): it writes a new
/// version only while `expectedVersionNumber` is the latest, else refuses `workflow.version.stale`,
/// and identical content and locks keep the current version. A Restore
/// names the version it repeats in `restoredVersionNumber`, whose package locks it keeps, and a
/// name another workflow holds, compared ignoring case, is refused with
/// `workflow.definition.refused`, finding `nameTaken`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowDefinitionUpdateRequest {
    /// The workflow.
    pub definition_id: WorkflowDefinitionId,
    /// The version the author loaded, which must still be the latest.
    pub expected_version_number: SafeInt<1>,
    /// The document.
    #[garde(dive)]
    pub document: WorkflowDocument,
    /// Absent when supplying a complete document with a replacement pin map.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorkflowBuilderSave")]
    pub builder_save: Option<WorkflowBuilderSave>,
    /// For a builder save, the exact draft held. Omitting it requires no draft.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SavedWorkflowDraft")]
    #[garde(dive)]
    pub expected_draft: Option<Box<SavedWorkflowDraft>>,
    /// On a Restore, the older version the document repeats.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub restored_version_number: Option<SafeInt<1>>,
}

/// The `workflow.definition.update` result: the new version of the requested definition, or its
/// latest where both the document and its locks are unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowDefinitionUpdateResponse {
    /// The workflow.
    pub definition_id: WorkflowDefinitionId,
    /// The version's number.
    pub version_number: SafeInt<1>,
    /// The version's id, the one a run start takes.
    pub workflow_version_id: WorkflowVersionId,
    /// The hash of its hashed body.
    pub content_hash: WorkflowContentHash,
    /// The pins on the saved nodes after applying this edit and concurrent pin changes.
    #[garde(dive)]
    pub pin_data: Record<String, Vec<WorkflowPinnedItem>>,
    /// Each Code step without a package lock and why. Empty when all packages are locked.
    pub package_warnings: Vec<WorkflowCodePackageWarning>,
    /// When it was saved.
    #[garde(dive)]
    pub created_at: WireInstant,
}

/// The `workflow.definition.delete` input.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowDefinitionDeleteRequest {
    /// The workflow.
    pub definition_id: WorkflowDefinitionId,
}

/// The `workflow.definition.delete` result. The delete is soft: the runs that pinned the
/// definition's versions stay readable, and the reply counts them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowDefinitionDeleteResponse {
    /// The workflow.
    pub definition_id: WorkflowDefinitionId,
    /// Always `true`.
    pub deleted: True,
    /// How many runs stay readable.
    pub retained_run_count: SafeInt<0>,
}

// workflow.definition.export and workflow.definition.import

/// The `workflow.definition.export` input: the daemon writes one version's canonical file, its body
/// and, unless `includeLayout` is false, its layout, with each Code node's package lock. `filePath`
/// is the path main forwards in place of the token the platform's save chooser returned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowDefinitionExportRequest {
    /// The workflow.
    pub definition_id: WorkflowDefinitionId,
    /// The version's number; absent for the latest.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub version: Option<SafeInt<1>>,
    /// Whether the file carries the layout section; absent, it does.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "bool")]
    pub include_layout: Option<bool>,
    /// The file to write, the path main's relay put in place of the save chooser's token.
    pub file_path: FilesystemPath,
}

/// The `workflow.definition.export` result: the version written and its content hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowDefinitionExportResponse {
    /// The workflow.
    pub definition_id: WorkflowDefinitionId,
    /// The version's number.
    pub version_number: SafeInt<1>,
    /// The hash of its hashed body.
    pub content_hash: WorkflowContentHash,
}

/// The `workflow.definition.import` input: the daemon reads the picked file at `filePath` (main
/// forwards it in place of the open chooser's token) and creates the definition through the create
/// path, all or nothing. A name another workflow holds, compared ignoring case, is refused with
/// `workflow.definition.refused`, finding `nameTaken`, and an unknown schema version with
/// `workflow.definition.importSchemaUnknown`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowDefinitionImportRequest {
    /// The file to read.
    pub file_path: FilesystemPath,
}

methods! {
    /// The `workflow.*` methods over definitions: create, read, list, update, delete, export and
    /// import, the version reads, and the settings, draft, expression preview and webhook kept
    /// beside a workflow's versions.
    pub const WORKFLOW_DEFINITION_METHOD_DESCRIPTORS = [
        /// Saves a new workflow as its first version; also Duplicate.
        WorkflowDefinitionCreate = mutation "workflow.definition.create" {
            mutating: true,
            params: WorkflowDefinitionCreateRequest,
            result: WorkflowDefinitionCreateResponse,
            refusals: [WorkflowDefinitionRefused, WorkflowVersionNotFound, WorkflowDraftChanged],
        },
        /// Reads one definition at a version, the latest by default.
        WorkflowDefinitionRead = query "workflow.definition.read" {
            mutating: false,
            params: WorkflowDefinitionReadRequest,
            result: WorkflowDefinitionReadResponse,
            refusals: [WorkflowDefinitionNotFound, WorkflowVersionNotFound],
        },
        /// Lists one page of every workflow in the one library.
        WorkflowDefinitionList = query "workflow.definition.list" {
            mutating: false,
            params: WorkflowDefinitionListRequest,
            result: WorkflowDefinitionListResponse,
            refusals: [WorkflowCursorUnresolvable],
        },
        /// Reads one saved version.
        WorkflowVersionRead = query "workflow.version.read" {
            mutating: false,
            params: WorkflowVersionReadRequest,
            result: WorkflowVersionReadResponse,
            refusals: [WorkflowDefinitionNotFound, WorkflowVersionNotFound],
        },
        /// Reads every version of the definition a version id belongs to.
        WorkflowVersionList = query "workflow.version.list" {
            mutating: false,
            params: WorkflowVersionListRequest,
            result: WorkflowVersionListResponse,
            refusals: [WorkflowVersionNotFound],
        },
        /// Saves a new version of a workflow: Save, Restore and a schedule change.
        WorkflowDefinitionUpdate = mutation "workflow.definition.update" {
            mutating: true,
            params: WorkflowDefinitionUpdateRequest,
            result: WorkflowDefinitionUpdateResponse,
            refusals: [
                WorkflowDefinitionNotFound,
                WorkflowVersionNotFound,
                WorkflowVersionStale,
                WorkflowDraftChanged,
                WorkflowDefinitionRefused,
            ],
        },
        /// Deletes a workflow, softly: its runs stay readable.
        WorkflowDefinitionDelete = mutation "workflow.definition.delete" {
            mutating: true,
            params: WorkflowDefinitionDeleteRequest,
            result: WorkflowDefinitionDeleteResponse,
            refusals: [WorkflowDefinitionNotFound],
        },
        /// Writes one version's canonical file to the file the person picked.
        WorkflowDefinitionExport = mutation "workflow.definition.export" {
            mutating: true,
            params: WorkflowDefinitionExportRequest,
            result: WorkflowDefinitionExportResponse,
            refusals: [WorkflowDefinitionNotFound, WorkflowVersionNotFound],
        },
        /// Reads the file the person picked and saves it through the create path.
        WorkflowDefinitionImport = mutation "workflow.definition.import" {
            mutating: true,
            params: WorkflowDefinitionImportRequest,
            result: WorkflowDefinitionCreateResponse,
            refusals: [WorkflowDefinitionRefused, WorkflowDefinitionImportSchemaUnknown],
        },
        /// Posts a confirmation on success. Refusals return directly to the composer.
        WorkflowCommandExecute = mutation "workflow.command.execute" {
            mutating: true,
            params: WorkflowCommandExecuteRequest,
            result: EmptyPayload,
            refusals: [
                SessionNotFound,
                WorkflowDefinitionNotFound,
                WorkflowVersionNotFound,
                WorkflowVersionStale,
                WorkflowDefinitionRefused,
                WorkflowTriggerUnarmable,
                WorkflowRunNotFound,
                WorkflowRunNotCancelable,
                WorkflowRunResumeNotParked,
                WorkflowRunResumeAwaitsAnswer,
            ],
        },
        /// Sets whether the triggers are armed.
        WorkflowEnabledUpdate = mutation "workflow.enabled.update" {
            mutating: true,
            params: WorkflowEnabledUpdateRequest,
            result: WorkflowEnabledUpdateResponse,
            refusals: [WorkflowDefinitionNotFound, WorkflowTriggerUnarmable],
        },
        /// Saves the canvas layout without a new version.
        WorkflowLayoutUpdate = mutation "workflow.layout.update" {
            mutating: true,
            params: WorkflowLayoutUpdateRequest,
            result: WorkflowDefinitionSettingResponse,
            refusals: [WorkflowDefinitionNotFound],
        },
        /// Replaces the workflow's tags without a new version.
        WorkflowTagsUpdate = mutation "workflow.tags.update" {
            mutating: true,
            params: WorkflowTagsUpdateRequest,
            result: WorkflowDefinitionSettingResponse,
            refusals: [WorkflowDefinitionNotFound],
        },
        /// Sets the level every run of the workflow uses, without a new version.
        WorkflowPermissionLevelUpdate = mutation "workflow.permissionLevel.update" {
            mutating: true,
            params: WorkflowPermissionLevelUpdateRequest,
            result: WorkflowPermissionLevelUpdateResponse,
            refusals: [WorkflowDefinitionNotFound],
        },
        /// Sets the background browser every later run of the workflow uses, without a new
        /// version.
        WorkflowBackgroundBrowserUpdate = mutation "workflow.backgroundBrowser.update" {
            mutating: true,
            params: WorkflowBackgroundBrowserUpdateRequest,
            result: WorkflowBackgroundBrowserUpdateResponse,
            refusals: [WorkflowDefinitionNotFound],
        },
        /// Sets the provider every later run of the workflow starts with, without a new version.
        WorkflowProviderUpdate = mutation "workflow.provider.update" {
            mutating: true,
            params: WorkflowProviderUpdateRequest,
            result: WorkflowProviderUpdateResponse,
            refusals: [WorkflowDefinitionNotFound, ProviderNotFound],
        },
        /// Pins or unpins a node's test data without a new version.
        WorkflowPinDataUpdate = mutation "workflow.pinData.update" {
            mutating: true,
            params: WorkflowPinDataUpdateRequest,
            result: WorkflowPinDataUpdateResponse,
            refusals: [WorkflowDefinitionNotFound, WorkflowDefinitionRefused, WorkflowVersionStale],
        },
        /// Holds the builder's unsaved draft so it survives a reload.
        WorkflowDraftUpdate = mutation "workflow.draft.update" {
            mutating: true,
            params: WorkflowDraftUpdateRequest,
            result: WorkflowDraftUpdateResponse,
            refusals: [WorkflowDefinitionNotFound, WorkflowDraftChanged],
        },
        /// Reads the held draft back after a reload; a workflow with no draft held reads as none.
        WorkflowDraftRead = query "workflow.draft.read" {
            mutating: false,
            params: WorkflowDraftReadRequest,
            result: WorkflowDraftReadResponse,
            refusals: [],
        },
        /// Evaluates one expression against an item of the last run; never resolves a secret.
        WorkflowExpressionPreview = query "workflow.expression.preview" {
            mutating: false,
            params: WorkflowExpressionPreviewRequest,
            result: WorkflowExpressionPreviewResponse,
            refusals: [WorkflowDefinitionNotFound],
        },
        /// Reads the structural difference between two versions of one workflow.
        WorkflowVersionDiffRead = query "workflow.version.diff.read" {
            mutating: false,
            params: WorkflowVersionDiffReadRequest,
            result: WorkflowVersionDiffReadResponse,
            refusals: [WorkflowVersionNotFound, WorkflowVersionDiffCrossWorkflow],
        },
        /// Creates or replaces the workflow's webhook token, shown once.
        WorkflowWebhookTokenRotate = mutation "workflow.webhookToken.rotate" {
            mutating: true,
            params: WorkflowWebhookTokenRotateRequest,
            result: WorkflowWebhookTokenRotateResponse,
            refusals: [WorkflowDefinitionNotFound, WorkflowWebhookTokenStale],
        },
        /// Reads the listener and, for the selected workflow, its webhook activity.
        WorkflowWebhookListenerRead = query "workflow.webhookListener.read" {
            mutating: false,
            params: WorkflowWebhookListenerReadRequest,
            result: WorkflowWebhookListenerReadResponse,
            refusals: [WorkflowDefinitionNotFound],
        },
    ];
}

/// The TypeScript module of the definition methods and the definition methods' table.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "workflow/definition/methods",
    doc: "The `workflow.*` methods over definitions: create, read, list, update, delete, export \
          and import, and the one method table for every definition method.",
    definitions: &[
        Definition::read::<WorkflowCommandExecuteRequest>(),
        Definition::read::<WorkflowCommand>(),
        Definition::read::<WorkflowScheduleRefusalReason>(),
        Definition::read::<WorkflowCreateOrigin>(),
        Definition::read::<WorkflowDefinitionCreateRequest>(),
        Definition::read::<WorkflowDefinitionCreateResponse>(),
        Definition::read::<WorkflowDefinitionReadRequest>(),
        Definition::read::<WorkflowDefinitionReadWithWebhookToken>(),
        Definition::read::<WorkflowDefinitionReadWithoutWebhookToken>(),
        Definition::read::<WorkflowDefinitionReadResponse>(),
        Definition::read::<WorkflowDefinitionListCursor>(),
        Definition::read::<WorkflowDefinitionListRequest>(),
        Definition::read::<WorkflowDefinitionLastRun>(),
        Definition::read::<WorkflowDefinitionSchedule>(),
        Definition::read::<WorkflowSkippedFire>(),
        Definition::read::<WorkflowDefinitionSummary>(),
        Definition::read::<WorkflowDefinitionListResponse>(),
        Definition::read::<WorkflowBuilderSave>(),
        Definition::read::<WorkflowDefinitionUpdateRequest>(),
        Definition::read::<WorkflowDefinitionUpdateResponse>(),
        Definition::read::<WorkflowDefinitionDeleteRequest>(),
        Definition::read::<WorkflowDefinitionDeleteResponse>(),
        Definition::read::<WorkflowDefinitionExportRequest>(),
        Definition::read::<WorkflowDefinitionExportResponse>(),
        Definition::read::<WorkflowDefinitionImportRequest>(),
    ],
    constants: &[],
    method_tables: &[&WORKFLOW_DEFINITION_METHOD_DESCRIPTORS],
};
