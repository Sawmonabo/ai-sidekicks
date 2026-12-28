//! A session's work in its provider's own cloud. The daemon only calls the provider's cloud verbs
//! and never runs the remote work, so the work's state is only what its provider reported. Cloud
//! work is one of two kinds, with the provider as data: a task with attempts, which reports
//! `pending`, `ready`, `applied` or `error`, or a cloud session, which reads no status and stays
//! `submitted`. The shape is split by kind so neither carries the other's states.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::VariantArray;

use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::free_form_string::FilesystemPath;
use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::method::methods;
use crate::provider::account::record::ProviderAccountId;
use crate::provider::id::ProviderId;
use crate::session::id::SessionId;
use crate::session::methods::SessionTargetRequest;
use crate::session::restore::SnapshotId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::web_address::HttpsAddress;
use crate::wire::id::ClientUuid;
use crate::wire::integer::{BoundedInt, SafeInt};
use crate::wire::literal;
use crate::wire::text::{FreeFormText, NonBlankText, NonEmptyText, branded_text};
use crate::wire::{NullableSchema, nullable};

ts_constants! {
    /// The longest cloud task id the daemon accepts.
    pub const CLOUD_TASK_ID_MAX_LEN: usize = 256;
    /// The longest cloud environment label the daemon accepts.
    pub const CLOUD_ENVIRONMENT_LABEL_MAX_LEN: usize = 256;
    /// The most attempts one cloud task runs: its provider's own bound.
    pub const CLOUD_TASK_ATTEMPTS_MAX: i64 = 4;
    /// Every reason an account is not entitled to the cloud, for the session menu that shows why.
    CLOUD_ACCOUNT_NOT_ENTITLED_REASONS = CloudAccountNotEntitledReason::VARIANTS;
}

branded_text! {
    /// The id the provider gave its cloud work: a task's id, or a cloud session's id.
    pub struct CloudTaskId(1..=CLOUD_TASK_ID_MAX_LEN);
}

/// One attempt of a cloud task, counted from 1.
pub type CloudTaskAttempt = BoundedInt<1, CLOUD_TASK_ATTEMPTS_MAX>;

/// The event id of the last patch claim, conversation import or original submission.
pub type CloudTaskRevision = FreeFormText<EVENT_FIELD_MAX_LEN>;

/// The label of a cloud environment, as the account's tasks name it or as typed.
pub type CloudEnvironmentLabel = FreeFormText<CLOUD_ENVIRONMENT_LABEL_MAX_LEN>;

/// Why the account is not entitled to the provider's cloud: it is signed in a way that lacks it.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, VariantArray,
)]
#[serde(rename_all = "camelCase")]
pub enum CloudAccountNotEntitledReason {
    /// The account's stored sign-in kind lacks the provider's cloud, as an API key does.
    SignInKindNotEntitled,
}

/// The `cloud.accountNotEntitled` refusal's details: why, and the session's provider, so the
/// screen draws that provider's own sentence and remedy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloudAccountNotEntitledDetails {
    /// Why.
    pub reason: CloudAccountNotEntitledReason,
    /// The session's provider.
    pub provider: ProviderId,
}

/// What the provider reported when a task's attempt was applied to the session's folder: all of
/// it, part of it with the paths it skipped and the paths in conflict, or an error in the
/// provider's own words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "outcome",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum CloudBringBack {
    /// All of it was applied.
    Applied {
        /// The file checkpoint immediately before this attempt was applied.
        snapshot_id: SnapshotId,
    },
    /// Part of it was applied.
    Partial {
        /// The file checkpoint immediately before this attempt was applied.
        snapshot_id: SnapshotId,
        /// The paths it skipped.
        skipped_paths: Vec<FilesystemPath>,
        /// The paths in conflict.
        conflicting_paths: Vec<FilesystemPath>,
    },
    /// The apply failed.
    Error {
        /// The provider's message.
        message: NonEmptyText,
    },
}

literal! {
    /// The kind of a cloud task with attempts.
    pub enum CloudTaskKind = "task";
    /// The kind of a cloud session.
    pub enum CloudSessionKind = "session";
    /// The state of a cloud task its provider reported as failed.
    pub enum CloudTaskErrorState = "error";
    /// The one state of a cloud session.
    pub enum CloudSessionState = "submitted";
}

/// A state of a cloud task its provider reported without an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum CloudTaskState {
    /// Running in the cloud.
    Pending,
    /// Done, waiting to be brought back.
    Ready,
    /// Brought back.
    Applied,
}

/// Declares one arm of a cloud task with the members every arm repeats.
macro_rules! cloud_task {
    ($(#[doc = $doc:literal])+ $name:ident { $($extra:tt)* }) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        #[schemars(inline)]
        pub struct $name {
            /// Always `task`.
            pub kind: CloudTaskKind,
            /// The task.
            pub task_id: CloudTaskId,
            /// The session that sent it.
            pub session_id: SessionId,
            /// The provider whose cloud runs it.
            pub provider: ProviderId,
            /// Its address on the provider's site, as the start printed it.
            pub url: HttpsAddress<{ usize::MAX }>,
            /// The environment it runs in.
            pub environment: CloudEnvironmentLabel,
            /// The selected native environment when the list supplied its id.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "CloudEnvironmentLabel")]
            pub environment_id: Option<CloudEnvironmentLabel>,
            /// How many attempts it runs.
            pub attempts: CloudTaskAttempt,
            /// The last bring-back of this task, or `null` before the first.
            #[serde(deserialize_with = "nullable")]
            #[schemars(with = "NullableSchema<CloudBringBack>")]
            pub bring_back: Option<CloudBringBack>,
            $($extra)*
        }
    };
}

cloud_task! {
    /// A cloud task its provider reported without an error.
    CloudTaskReported {
        /// Its state.
        pub state: CloudTaskState,
    }
}

cloud_task! {
    /// A cloud task its provider reported as failed.
    CloudTaskFailed {
        /// Always `error`.
        pub state: CloudTaskErrorState,
        /// The provider's own message, or `null` where the provider's route returns none; the
        /// task's page at `url` shows it.
        #[serde(deserialize_with = "nullable")]
        #[schemars(with = "NullableSchema<NonEmptyText>")]
        pub error_message: Option<NonEmptyText>,
    }
}

/// A cloud session: its state is `submitted` for its whole life, and `url` is its address on the
/// provider's site.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct CloudSession {
    /// Always `session`.
    pub kind: CloudSessionKind,
    /// The name the provider gave the conversation, also used when importing it.
    pub title: NonEmptyText,
    /// The cloud session.
    pub task_id: CloudTaskId,
    /// The session that sent it.
    pub session_id: SessionId,
    /// The provider whose cloud holds it.
    pub provider: ProviderId,
    /// Always `submitted`.
    pub state: CloudSessionState,
    /// Its address on the provider's site.
    pub url: HttpsAddress<{ usize::MAX }>,
}

/// One piece of a session's cloud work, with only the state its provider reported.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
#[garde(allow_unvalidated)]
pub enum CloudWork {
    /// A task its provider reported without an error.
    Task(CloudTaskReported),
    /// A task its provider reported as failed.
    FailedTask(CloudTaskFailed),
    /// A cloud session.
    Session(CloudSession),
}

/// A cloud prompt belongs to its submitting session. Forks keep the prompt
/// and its origin without the task id, account or permission to act on it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged, rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum CloudTaskLink {
    /// The original submission. Later reads and applications use this account.
    Submitted {
        /// The work.
        task_id: CloudTaskId,
        /// The account it runs under.
        provider_account_id: ProviderAccountId,
        /// What to follow until the task first appears. Sessions need no poll.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "CloudTaskSubmission")]
        submission: Option<CloudTaskSubmission>,
    },
    /// Historical context, including in a fork of a fork.
    Inherited {
        /// The agent never received this prompt as a local message.
        inherited_from_parent: crate::wire::True,
    },
}

/// A submitted task's launch details, so polling can resume even before its first report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloudTaskSubmission {
    /// The provider the task was started on.
    pub provider: ProviderId,
    /// Its address as printed by the provider.
    pub url: HttpsAddress<{ usize::MAX }>,
    /// The environment the task runs in.
    pub environment: CloudEnvironmentLabel,
    /// The exact environment selected in the provider's list, absent for a typed label.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "CloudEnvironmentLabel")]
    pub environment_id: Option<CloudEnvironmentLabel>,
    /// How many attempts were requested.
    pub attempts: CloudTaskAttempt,
}

/// The destination offered when the person armed their next message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloudDestination {
    /// Which cloud operation the person chose.
    pub kind: CloudWorkKind,
    /// The session's provider.
    pub provider: ProviderId,
    /// The account whose environments and cloud work the composer can use.
    pub provider_account_id: ProviderAccountId,
}

/// A typed label or an environment from this account's task list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloudEnvironment {
    /// The name the person sees.
    pub label: CloudEnvironmentLabel,
    /// When present the command uses this id even if another environment has the same name.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "CloudEnvironmentLabel")]
    pub id: Option<CloudEnvironmentLabel>,
}

/// `cloud.task.start` sends one message to the session's provider's cloud.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct CloudTaskStartRequest {
    /// The session.
    pub session_id: SessionId,
    /// The selected session binding and operation.
    pub target: CloudDestination,
    /// Retries of the same send keep this key.
    pub client_idempotency_key: ClientUuid,
    /// The message.
    pub prompt: NonBlankText,
    /// The chosen environment.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "CloudEnvironment")]
    pub environment: Option<CloudEnvironment>,
    /// How many attempts to run.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "CloudTaskAttempt")]
    pub attempts: Option<CloudTaskAttempt>,
}

/// The new work's id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct CloudTaskStartResponse {
    /// The new work.
    pub task_id: CloudTaskId,
}

/// Which controls the composer shows for this provider's cloud.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum CloudWorkKind {
    /// The person picks an environment and an attempt count.
    Task,
    /// The person sends the prompt alone.
    Session,
}

/// Whether the session can send to its provider's cloud, read from stored data with no process:
/// absent, unavailable for one of two reasons, or available.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum CloudTaskAvailability {
    /// A chat or terminal session, or a provider without cloud tasks: the menu has no row.
    Absent {},
    /// The account's sign-in kind lacks the provider's cloud: the row is grayed with this reason.
    AccountNotEntitled {
        /// Why.
        reason: CloudAccountNotEntitledReason,
        /// The session's provider, whose own sentence the row draws.
        provider: ProviderId,
        /// The driver's explanation of which sign-in to use.
        message: String,
    },
    /// The provider needs a GitHub remote and the project has none: the row is grayed with this
    /// reason.
    GithubRemoteRequired {},
    /// The session can send to its provider's cloud.
    Available {
        /// The selection to keep until the person cancels or sends.
        target: CloudDestination,
    },
}

/// Read only the environments of the selected account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct CloudEnvironmentListRequest {
    /// The session that armed this message.
    pub session_id: SessionId,
    /// The selected account and operation.
    pub target: CloudDestination,
}

/// The environment labels the composer offers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct CloudEnvironmentListResponse {
    /// The last choice for this project and account, or `null` before its first.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<CloudEnvironment>")]
    pub project_environment: Option<CloudEnvironment>,
    /// The environments this account's tasks already name.
    pub environments: Vec<CloudEnvironment>,
}

/// A stored report with the actions the submitting installation can perform now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloudTaskView {
    /// History survives changes to the installed provider.
    pub task: CloudWork,
    /// Compare at the start of a bring-back, including after a release or Undo.
    pub revision: CloudTaskRevision,
    /// The provider can read the selected attempt.
    pub can_read_diff: bool,
    /// The provider can bring this work back and no previous claim blocks it.
    pub can_bring_back: bool,
}

/// The session's whole set of cloud work, sent first on subscribing and again on each change, so a
/// subscriber never composes changes into a set of its own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct CloudTaskSubscribeFrame {
    /// The session.
    pub session_id: SessionId,
    /// Its cloud work.
    pub tasks: Vec<CloudTaskView>,
}

/// `cloud.task.read`: the cloud work to read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct CloudTaskReadRequest {
    /// The work.
    pub task_id: CloudTaskId,
}

/// `cloud.task.diff.read` and `cloud.task.apply`: one task's attempt, `attempt` picking one of a
/// task's several; for `cloud.task.apply` on a cloud session, the session to pull back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct CloudTaskAttemptRequest {
    /// The work.
    pub task_id: CloudTaskId,
    /// The attempt.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "CloudTaskAttempt")]
    pub attempt: Option<CloudTaskAttempt>,
}

/// Bring back the exact report the person chose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct CloudTaskApplyRequest {
    /// The selected task and attempt.
    pub target: CloudTaskAttemptRequest,
    /// The observed task revision.
    pub revision: CloudTaskRevision,
}

/// The attempt's diff as the provider prints it, for the review pane to show read-only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct CloudTaskDiffReadResponse {
    /// The task.
    pub task_id: CloudTaskId,
    /// The attempt.
    pub attempt: CloudTaskAttempt,
    /// Its diff.
    pub diff: String,
}

/// What bringing cloud work back did: for a task, what the apply reported; for a cloud session,
/// the new session the returned work opened as.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum CloudTaskApplyResponse {
    /// A task's attempt was applied to the session's folder after a file checkpoint.
    Task {
        /// What the apply reported.
        bring_back: CloudBringBack,
    },
    /// A cloud session was pulled into a new worktree and imported as a new session.
    Session {
        /// The new session.
        session_id: SessionId,
    },
}

/// Exclusive claim on one ready attempt before any file is published.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloudTaskCheckpointedPayload {
    /// The exact report reviewed before preparing the patch.
    pub task: CloudTaskReported,
    /// The first task read's revision, which an intervening Undo cannot restore.
    pub revision: CloudTaskRevision,
    /// Which attempt produced the patch.
    pub attempt: CloudTaskAttempt,
    /// The checkpoint that can undo this application.
    pub snapshot_id: SnapshotId,
    /// Checkout-relative paths in checkpoint version order.
    pub planned_paths: Vec<FilesystemPath>,
    /// Paths the merge could not prepare.
    pub skipped_paths: Vec<FilesystemPath>,
    /// Prepared paths containing conflicts.
    pub conflicting_paths: Vec<FilesystemPath>,
}

/// The `cloud.task.updated` payload: cloud work was sent, its provider reported a new state, or it
/// was brought back. It carries the whole work as it now stands, so the session's record of its
/// cloud work is the latest of these per id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloudTaskUpdatedPayload {
    /// The work.
    pub task: CloudWork,
    /// The new local conversation, committed atomically with this successful pull.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionId")]
    pub imported_session_id: Option<SessionId>,
    /// The claim released after verifying that no file changed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SnapshotId")]
    pub released_snapshot_id: Option<SnapshotId>,
    /// The number of saved versions Undo must account for on an applied or partial result.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub retained_file_count: Option<SafeInt<1>>,
}

methods! {
    /// The `cloud.*` methods.
    pub const CLOUD_METHOD_DESCRIPTORS = [
        /// Sends one message to the session's provider's cloud.
        CloudTaskStart = mutation "cloud.task.start" {
            mutating: true,
            params: CloudTaskStartRequest,
            result: CloudTaskStartResponse,
            refusals: [
                SessionNotFound,
                SessionChangeRefused,
                CloudTaskSessionKindUnsupported,
                ProviderCapabilityUnsupported,
                CloudAccountNotEntitled,
                CloudGithubRemoteRequired,
                CloudTaskEnvironmentRequired,
                ProviderUnavailable,
            ],
        },
        /// Reads whether the session can send to its provider's cloud, from stored data alone.
        CloudTaskAvailabilityRead = query "cloud.task.availability.read" {
            mutating: false,
            params: SessionTargetRequest,
            result: CloudTaskAvailability,
            refusals: [SessionNotFound],
        },
        /// Lists the environment labels the composer offers.
        CloudEnvironmentList = query "cloud.environment.list" {
            mutating: false,
            params: CloudEnvironmentListRequest,
            result: CloudEnvironmentListResponse,
            refusals: [SessionNotFound, ProviderUnavailable],
        },
        /// Follows the session's cloud work.
        CloudTaskSubscribe = subscription "cloud.task.subscribe" {
            mutating: false,
            params: SessionTargetRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: CloudTaskSubscribeFrame,
            refusals: [SessionNotFound],
        },
        /// Reads one piece of cloud work.
        CloudTaskRead = query "cloud.task.read" {
            mutating: false,
            params: CloudTaskReadRequest,
            result: CloudWork,
            refusals: [CloudTaskNotFound, CloudTaskNotReady],
        },
        /// Reads a ready task's diff.
        CloudTaskDiffRead = query "cloud.task.diff.read" {
            mutating: false,
            params: CloudTaskAttemptRequest,
            result: CloudTaskDiffReadResponse,
            refusals: [
                CloudTaskNotFound,
                CloudTaskDiffUnsupported,
                CloudTaskAttemptMissing,
                CloudTaskNotReady,
                ProviderUnavailable,
            ],
        },
        /// Brings cloud work back.
        CloudTaskApply = mutation "cloud.task.apply" {
            mutating: true,
            params: CloudTaskApplyRequest,
            result: CloudTaskApplyResponse,
            refusals: [
                CloudTaskNotFound,
                SessionChangeRefused,
                CloudTaskAttemptMissing,
                CloudTaskNotReady,
                CloudTaskApplyFailed,
                ProviderUnavailable,
            ],
        },
    ];
}

/// The TypeScript module of a session's cloud work.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "cloud",
    doc: "A session's work in its provider's own cloud: a task with attempts, or a cloud session.",
    definitions: &[
        Definition::read::<CloudTaskId>(),
        Definition::read::<CloudAccountNotEntitledReason>(),
        Definition::read::<CloudAccountNotEntitledDetails>(),
        Definition::read::<CloudBringBack>(),
        Definition::read::<CloudTaskState>(),
        Definition::read::<CloudWork>(),
        Definition::read::<CloudDestination>(),
        Definition::read::<CloudEnvironment>(),
        Definition::read::<CloudTaskStartRequest>(),
        Definition::read::<CloudTaskStartResponse>(),
        Definition::read::<CloudTaskLink>(),
        Definition::read::<CloudTaskSubmission>(),
        Definition::read::<CloudWorkKind>(),
        Definition::read::<CloudTaskAvailability>(),
        Definition::read::<CloudEnvironmentListRequest>(),
        Definition::read::<CloudEnvironmentListResponse>(),
        Definition::read::<CloudTaskView>(),
        Definition::read::<CloudTaskSubscribeFrame>(),
        Definition::read::<CloudTaskReadRequest>(),
        Definition::read::<CloudTaskAttemptRequest>(),
        Definition::read::<CloudTaskApplyRequest>(),
        Definition::read::<CloudTaskDiffReadResponse>(),
        Definition::read::<CloudTaskApplyResponse>(),
        Definition::read::<CloudTaskCheckpointedPayload>(),
        Definition::read::<CloudTaskUpdatedPayload>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&CLOUD_METHOD_DESCRIPTORS],
};

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::CloudWork;

    #[test]
    fn a_failed_task_without_a_message_keeps_its_address() {
        let sent = json!({
            "kind": "task",
            "taskId": "task_e_1",
            "sessionId": "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c9d0e",
            "provider": "codex",
            "url": "https://chatgpt.com/codex/tasks/task_e_1",
            "environment": "web",
            "attempts": 1,
            "bringBack": null,
            "state": "error",
            "errorMessage": null,
        });
        let work: CloudWork =
            serde_json::from_value(sent.clone()).expect("a failed task without a message reads");
        assert!(matches!(work, CloudWork::FailedTask(_)), "{work:?}");
        assert_eq!(serde_json::to_value(&work).expect("the work writes"), sent);
    }
}
