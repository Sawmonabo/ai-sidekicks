//! A plan, its pending decisions and its verdict. A plan turn ends with a held request on one
//! provider and a plan item on the other; the daemon turns either into one plan record the screen
//! renders (`plan.proposed`) and one call answers (`plan.resolve`), and records the outcome as
//! `plan.accepted`, `plan.handedOff` or `plan.kept` so the system messages survive a reload. A held
//! request that ends with no answer, or a newer plan of the same session, settles the plan `open`
//! with `plan.hold.ended`, and a hand-off whose fresh session is gone before its first turn returns
//! the plan to `waiting` the same way. A hand-off step that did not finish is recorded as
//! `plan.handOff.failed`, a delivered seed as `plan.handOff.completed`. The first answer settles
//! the plan everywhere. A later answer reads back the settled state.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{IntoStaticStr, VariantArray};

use crate::artifacts::id::ArtifactId;
use crate::error::ERROR_MESSAGE_MAX_LEN;
use crate::free_form_string::FilesystemPath;
use crate::internal::branded::branded_uuid_id;
use crate::method::methods;
use crate::provider::id::ProviderId;
use crate::run::id::RunId;
use crate::session::controls::methods::PermissionLevel;
use crate::session::id::SessionId;
use crate::trust_statement::DeviceId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::integer::SafeInt;
use crate::wire::text::FreeFormText;

branded_uuid_id! {
    /// The daemon-minted id of one plan record, stable across a reload and every device.
    PlanId
}

/// Where a plan stands: `waiting` while its card is up, `accepted` after it is built here,
/// `handedOff` after it is built in a fresh session, and `open` after the person keeps planning,
/// which answers the held request and leaves the plan as a record the next plan replaces.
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
    VariantArray,
    IntoStaticStr,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum PlanState {
    /// Its card is up.
    Waiting,
    /// Being built here.
    Accepted,
    /// Being built in a fresh session.
    HandedOff,
    /// The person kept planning.
    Open,
}

/// `plan.proposed`: the plan as the agent wrote it, never read off the disk, with the daemon's
/// count of its top-level steps and the files it names, and the artifact that keeps it, written
/// before this event. `planFilePath` is present only where the provider wrote the plan as a file;
/// `holdsRequest` says a held provider request waits on the verdict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanProposedPayload {
    /// The plan.
    pub plan_id: PlanId,
    /// The session.
    pub session_id: SessionId,
    /// The run that proposed it.
    pub run_id: RunId,
    /// Its title.
    pub title: String,
    /// Its text.
    pub text: String,
    /// How many top-level steps it has.
    pub step_count: SafeInt<0>,
    /// How many files it names.
    pub file_count: SafeInt<0>,
    /// The file the provider wrote it to.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FilesystemPath")]
    pub plan_file_path: Option<FilesystemPath>,
    /// The artifact that keeps the plan.
    pub artifact_id: ArtifactId,
    /// Whether a held provider request waits on the verdict.
    pub holds_request: bool,
}

/// `plan.accepted`: the plan is being built in its own session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanAcceptedPayload {
    /// The plan.
    pub plan_id: PlanId,
    /// The session.
    pub session_id: SessionId,
    /// The device whose verdict it was.
    pub device_id: DeviceId,
}

/// `plan.kept`: the person kept planning; the provider went back to planning and the plan stays a
/// record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanKeptPayload {
    /// The plan.
    pub plan_id: PlanId,
    /// The session.
    pub session_id: SessionId,
    /// The device whose verdict it was.
    pub device_id: DeviceId,
}

/// Why a plan's hold ended with no verdict: its turn was interrupted, the provider withdrew its
/// request, its run ended (a restart of the background service among the ways a run ends), a newer
/// plan of the same session took its place, or the fresh session it was handed to was archived,
/// closed or purged before its first turn was admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum PlanHoldEndedReason {
    /// Its turn was interrupted.
    Interrupted,
    /// The provider withdrew the request.
    Withdrawn,
    /// Its run ended.
    RunEnded,
    /// A newer plan of the same session took its place.
    Superseded,
    /// The fresh session it was handed to was archived, closed or purged before its first turn was
    /// admitted, so the plan waits again, holding no request.
    FreshSessionGone,
}

/// `plan.hold.ended`: the plan's hold ended with no verdict. The plan settles `open`, its card
/// closing on every device and the plan staying readable, except after `freshSessionGone`, where it
/// waits again with its card up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanHoldEndedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The plan.
    pub plan_id: PlanId,
    /// Why the hold ended.
    pub reason: PlanHoldEndedReason,
    /// The proposing run when this card returns after the fresh session goes.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RunId")]
    pub restored_run_id: Option<RunId>,
}

/// `plan.handedOff`: the plan seeded a fresh session, which the system message opens.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanHandedOffPayload {
    /// The plan.
    pub plan_id: PlanId,
    /// The planning session.
    pub session_id: SessionId,
    /// The session it seeded.
    pub fresh_session_id: SessionId,
    /// The device whose verdict it was.
    pub device_id: DeviceId,
}

/// A step of a hand-off after the plan reads handed off, in the order they run: the fresh
/// session's birth, its folder's bind, the planning transcript's file, the plan's copy into the
/// fresh session, its activation, and the plan sent as its first message.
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
    VariantArray,
    IntoStaticStr,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum PlanHandOffStep {
    /// The fresh session's birth.
    Birth,
    /// The bind of the folder it works in.
    Bind,
    /// The planning transcript's file.
    TranscriptFile,
    /// The plan's copy into the fresh session.
    SeedPlan,
    /// The fresh session's activation.
    Activation,
    /// The plan sent as the fresh session's first message.
    SeedMessage,
}

/// `plan.handOff.failed`: a hand-off step did not finish; the plan stays handed off, and the next
/// `fresh` verdict runs the unfinished steps again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanHandOffFailedPayload {
    /// The plan.
    pub plan_id: PlanId,
    /// The fresh session.
    pub fresh_session_id: SessionId,
    /// The step that did not finish.
    pub step: PlanHandOffStep,
    /// Why the step did not finish, in the words of its failure.
    pub cause: FreeFormText<ERROR_MESSAGE_MAX_LEN>,
}

/// The fresh session accepted its seed. A retry clears its failure in every open client.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanHandOffCompletedPayload {
    /// The plan.
    pub plan_id: PlanId,
    /// The fresh session.
    pub fresh_session_id: SessionId,
}

/// The details a `plan.handOffUnfinished` refusal carries: the fresh session and the step that did
/// not finish.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanHandOffUnfinishedDetails {
    /// The fresh session.
    pub fresh_session_id: SessionId,
    /// The step that did not finish.
    pub step: PlanHandOffStep,
}

/// The session a `fresh` verdict mints: the provider it runs and the level it starts at, the
/// planning session's level or, where that provider cannot give it, one of that provider's levels
/// the person picks. The rest is the planning session's: the same project and worktree, the
/// provider's current account, and the plan as the seed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanFreshSession {
    /// The provider.
    pub provider_name: ProviderId,
    /// The level.
    pub level: PermissionLevel,
    /// The unavailable source level, only when the person picked a replacement.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PermissionLevel")]
    pub fallback_for: Option<PermissionLevel>,
}

/// The session whose plan decisions and interrupted hand-offs need attention.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PlanPendingRequest {
    /// The planning session.
    pub session_id: SessionId,
}

/// The facts the card needs from a proposal, without another copy of its Markdown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WaitingPlan {
    /// The plan to answer.
    pub plan_id: PlanId,
    /// The first heading or first line of the plan.
    pub title: String,
    /// How many top-level steps it has.
    pub step_count: SafeInt<0>,
    /// How many files it names.
    pub file_count: SafeInt<0>,
}

/// A hand-off that can resume with the original choice of provider and level.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FailedPlanHandOff {
    /// The most recent failed attempt.
    pub failure: PlanHandOffFailedPayload,
    /// The original destination.
    pub fresh: PlanFreshSession,
}

/// Outstanding decisions and retries, including those outside the loaded conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PlanPendingResponse {
    /// The current proposal if one still waits.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WaitingPlan")]
    pub waiting: Option<WaitingPlan>,
    /// A destination is recorded but the seed has not been queued or failed.
    pub is_handing_off: bool,
    /// Each unfinished hand-off whose last attempt failed.
    pub failures: Vec<FailedPlanHandOff>,
}

/// `plan.resolve`: the verdict on one plan, keep planning, build here, or build in a fresh
/// session; only `fresh` names the session to mint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "verdict",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum PlanResolveRequest {
    /// Keep planning.
    Keep {
        /// The planning session.
        session_id: SessionId,
        /// The plan.
        plan_id: PlanId,
    },
    /// Build here.
    Build {
        /// The planning session.
        session_id: SessionId,
        /// The plan.
        plan_id: PlanId,
    },
    /// Build in a fresh session.
    Fresh {
        /// The planning session.
        session_id: SessionId,
        /// The plan.
        plan_id: PlanId,
        /// The session to mint.
        fresh: PlanFreshSession,
    },
}

/// The `plan.resolve` result: the plan's state after the verdict, or the state an earlier verdict
/// settled, never `waiting`; only a handed-off plan names its fresh session, so the caller switches
/// to it without another read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum PlanResolveResponse {
    /// Being built here.
    Accepted {
        /// The plan.
        plan_id: PlanId,
    },
    /// Being built in a fresh session.
    HandedOff {
        /// The plan.
        plan_id: PlanId,
        /// The fresh session.
        fresh_session_id: SessionId,
    },
    /// The person kept planning.
    Open {
        /// The plan.
        plan_id: PlanId,
    },
}

methods! {
    /// The `plan.*` methods a client calls.
    pub const PLAN_METHOD_DESCRIPTORS = [
        /// Reads the plans of a session awaiting a verdict or retry.
        PlanPending = query "plan.pending" {
            mutating: false,
            params: PlanPendingRequest,
            result: PlanPendingResponse,
            refusals: [SessionNotFound],
        },
        /// Answers one plan.
        PlanResolve = mutation "plan.resolve" {
            mutating: true,
            params: PlanResolveRequest,
            result: PlanResolveResponse,
            refusals: [
                PlanNotFound,
                PlanHandOffUnfinished,
                SessionNotFound,
                ProjectNotFound,
                RepoMountNotFound,
                SessionGroupRefused,
                AgentDefinitionNotFound,
                AgentDefinitionUnreadable,
                AgentDefinitionResolutionRefused,
                WorkspaceModeUnsupported,
                WorkspaceRootUnavailable,
                RepoMountRootResolutionFailed,
                RepoMountOutsideTrustEnvelope,
                ProviderCapabilityUnsupported,
                ProviderUnavailable,
                ProviderTimeout,
                ProviderProcessEnded,
                ProviderCommandPathNotRunnable,
                SessionWorkingFolderMissing,
                SessionWorkingFolderIdentityMismatch,
                SessionWorktreeBranchGone,
                AgentQueueItemNotFound,
                AgentQueueItemChangeRefused,
                SkillPathRefused,
                SessionMessageResetRefused,
                SessionPermissionLevelNotOffered,
                SessionAlreadyClosed,
                SessionChangeRefused,
                ProviderAccountNotRegistered,
                AgentProviderAxisInvalid,
                AgentQueueItemPersistenceUnavailable,
                AgentQueueItemRunChanged,
            ],
        },
    ];
}

/// The TypeScript module of the plan record.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "plan",
    doc: "A plan, its pending decisions and its verdict.",
    definitions: &[
        Definition::read::<PlanId>(),
        Definition::read::<PlanState>(),
        Definition::read::<PlanProposedPayload>(),
        Definition::read::<PlanAcceptedPayload>(),
        Definition::read::<PlanKeptPayload>(),
        Definition::read::<PlanHoldEndedReason>(),
        Definition::read::<PlanHoldEndedPayload>(),
        Definition::read::<PlanHandedOffPayload>(),
        Definition::read::<PlanHandOffStep>(),
        Definition::read::<PlanHandOffFailedPayload>(),
        Definition::read::<PlanHandOffCompletedPayload>(),
        Definition::read::<PlanHandOffUnfinishedDetails>(),
        Definition::read::<PlanFreshSession>(),
        Definition::read::<WaitingPlan>(),
        Definition::read::<FailedPlanHandOff>(),
        Definition::read::<PlanPendingRequest>(),
        Definition::read::<PlanPendingResponse>(),
        Definition::read::<PlanResolveRequest>(),
        Definition::read::<PlanResolveResponse>(),
    ],
    constants: &[],
    method_tables: &[&PLAN_METHOD_DESCRIPTORS],
};
