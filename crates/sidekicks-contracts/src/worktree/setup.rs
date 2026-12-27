//! The progress and steps of a tree's setup. Each retry gets its own identity
//! so a later press on an old update cannot stop or repeat another attempt.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::internal::branded::branded_uuid_id;
use crate::project::PROJECT_SETUP_COMMAND_MAX_LEN;
use crate::repo::workspace::WORKSPACE_LAST_ERROR_MAX_LEN;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::integer::SafeInt;
use crate::wire::text::FreeFormText;
use crate::worktree::lifecycle::WorktreeId;

ts_constants! {
    /// The longest captured output a setup step carries; the daemon keeps the tail of a longer
    /// output, cut to this many code points of the text a terminal shows.
    pub const WORKTREE_SETUP_OUTPUT_MAX_LEN: usize = 32768;
}

branded_uuid_id! {
    /// One attempt at setting up a new worktree.
    WorktreeSetupAttemptId
}

/// The stages of setting a tree up, in the order they run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum WorktreeSetupStage {
    /// Making the tree.
    MakeTree,
    /// The project's own setup steps.
    ProjectSteps,
    /// Warming what the session reads first.
    WarmCaches,
}

/// Where one setup step stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum WorktreeSetupStepState {
    /// Not run yet.
    Pending,
    /// Running.
    Running,
    /// Succeeded.
    Succeeded,
    /// The person stopped the setup at this step.
    Canceled,
    /// Failed.
    Failed,
}

/// The latest setup state, kept while the daemon holds the tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum WorktreeSetupState {
    /// Running.
    Running,
    /// Succeeded.
    Succeeded,
    /// A stop has been requested and the current operation is settling.
    Canceling,
    /// Stopped at the person's request. Retry resumes at the canceled step.
    Canceled,
    /// A step failed.
    Failed,
    /// No setup is held for this worktree.
    NotRun,
}

/// One step of the setup, in run order. `error` and `output` are present on a failed step,
/// `output` also on a made tree's step whose checkout hook failed, and `elapsedMs` once the step
/// has run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeSetupStep {
    /// Its stage.
    pub stage: WorktreeSetupStage,
    /// What it is: the command, for a project step.
    pub label: FreeFormText<PROJECT_SETUP_COMMAND_MAX_LEN>,
    /// Where it stands.
    pub state: WorktreeSetupStepState,
    /// How long it ran, in milliseconds.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub elapsed_ms: Option<SafeInt<0>>,
    /// Why it failed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<WORKSPACE_LAST_ERROR_MAX_LEN>")]
    pub error: Option<FreeFormText<WORKSPACE_LAST_ERROR_MAX_LEN>>,
    /// The tail of its captured output, as a terminal shows it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<WORKTREE_SETUP_OUTPUT_MAX_LEN>")]
    pub output: Option<FreeFormText<WORKTREE_SETUP_OUTPUT_MAX_LEN>>,
}

/// One `worktree.setup.subscribe` emission: all steps for one tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorktreeSetupStatus {
    /// The tree.
    pub worktree_id: WorktreeId,
    /// The attempt to act on. Absent when no setup has run.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorktreeSetupAttemptId")]
    pub attempt_id: Option<WorktreeSetupAttemptId>,
    /// Where setup stands.
    pub state: WorktreeSetupState,
    /// Its steps.
    pub steps: Vec<WorktreeSetupStep>,
}

/// Subscribe to setup of this tree, including later retries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorktreeSetupRequest {
    /// The tree.
    pub worktree_id: WorktreeId,
}

/// Cancel or retry the exact setup attempt shown on the working line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorktreeSetupControl {
    /// The tree.
    pub worktree_id: WorktreeId,
    /// The attempt whose progress was shown.
    pub attempt_id: WorktreeSetupAttemptId,
}

/// The TypeScript module of a new tree's setup.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "worktree/setup",
    doc: "Setting up a new worktree, its progress, cancellation and retry.",
    definitions: &[
        Definition::read::<WorktreeSetupAttemptId>(),
        Definition::read::<WorktreeSetupStage>(),
        Definition::read::<WorktreeSetupStepState>(),
        Definition::read::<WorktreeSetupState>(),
        Definition::read::<WorktreeSetupStep>(),
        Definition::read::<WorktreeSetupStatus>(),
        Definition::read::<WorktreeSetupRequest>(),
        Definition::read::<WorktreeSetupControl>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
