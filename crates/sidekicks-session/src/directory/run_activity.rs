//! A session's activity: `waiting` while any of its runs in `runs` or a plan's card waits on the
//! person, else `running` while any of its runs works, else how its last run ended, which each
//! run's end event writes to `sessions.last_run_outcome`. A run reads as it does until its state
//! changes. The project list reads each project session's activity through
//! [`ProjectSessionActivityReader`]. Each run state change also moves the session's stored work
//! start, which the sessions list sends while the session works or waits.

use std::sync::LazyLock;

use rusqlite::{Connection, Row, named_params};
use serde_json::{Map, Value};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::directory::SessionActivity;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{SessionShape, SessionState};
use sidekicks_contracts::transcript::run_facts::RunStateEventType;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_workspace::project::records::{
    ProjectSessionActivity, ProjectSessionFacts, session_project_sql,
};

use crate::plan_holds::PlanHolds;

/// The statements [`ProjectSessionActivityReader`] prepares: every project's sessions, and the
/// sessions of the projects named.
pub const PROJECT_SESSION_ACTIVITY_STATEMENT_CAPACITY: usize = 2;

// The run states a session reads as waiting on the person.
const WAITING_RUN_STATES: [RunState; 2] = [RunState::WaitingForApproval, RunState::WaitingForInput];

/// The run states a session reads as working in.
pub const WORKING_RUN_STATES: [RunState; 3] =
    [RunState::Starting, RunState::Running, RunState::Pausing];

/// How a run event that ends a run's working time leaves its session, read from the event's
/// payload; `None` for every other event type. A paused run can go on, but its session reads idle
/// until it does.
pub(crate) fn run_outcome_of(
    event_type: SessionEventType,
    payload: &Map<String, Value>,
) -> Option<SessionActivity> {
    match event_type {
        SessionEventType::AgentRunCompleted => Some(SessionActivity::Done),
        // A terminal the daemon's own close produced is never read as a crash.
        SessionEventType::AgentRunFailed => Some(
            if payload.get("intendedClose") == Some(&Value::Bool(true)) {
                SessionActivity::Idle
            } else {
                SessionActivity::Failed
            },
        ),
        SessionEventType::AgentRunInterrupted
        | SessionEventType::AgentRunStopped
        | SessionEventType::AgentRunPaused => Some(SessionActivity::Idle),
        SessionEventType::AgentRunQueued
        | SessionEventType::AgentRunStarting
        | SessionEventType::AgentRunRunning
        | SessionEventType::AgentRunWaitingForApproval
        | SessionEventType::AgentRunWaitingForInput
        | SessionEventType::AgentRunPausing
        | SessionEventType::AgentRunRolledBack
        | SessionEventType::AgentRunParentCorrected
        | SessionEventType::AgentRunProviderInitialized
        | SessionEventType::AgentRunEffortReported
        | SessionEventType::AgentTurnStarted
        | SessionEventType::AgentTurnSteered
        | SessionEventType::AgentTurnCompleted
        | SessionEventType::AgentTurnInterrupted
        | SessionEventType::AgentChildrenStopped
        | SessionEventType::AgentTurnFailed
        | SessionEventType::AgentRunWorkerShuttingDown
        | SessionEventType::AgentRunContextWindowExceeded
        | SessionEventType::AgentRunStepLimitReached
        | SessionEventType::AgentRunTokenLimitReached
        | SessionEventType::AgentRunRecoveryRequested
        | SessionEventType::AgentRunRecoveryStepsUnseen
        | SessionEventType::AgentRunRecoveryStepsAdded
        | SessionEventType::AgentRunRecoveryResolved
        | SessionEventType::AgentRunRefusalChoiceRequested
        | SessionEventType::AgentRunRefusalChoiceResolved
        | SessionEventType::AgentRunUsageCreditsChoiceRequested
        | SessionEventType::AgentRunUsageCreditsChoiceResolved
        | SessionEventType::AgentMessageSent
        | SessionEventType::AgentThinkingUpdated
        | SessionEventType::AgentToolCallInvoked
        | SessionEventType::AgentToolCallBackgrounded
        | SessionEventType::AgentToolCallCompleted
        | SessionEventType::AgentToolCallFailed
        | SessionEventType::AgentSubagentStarted
        | SessionEventType::AgentSubagentProgress
        | SessionEventType::AgentSubagentCompleted
        | SessionEventType::AgentSubagentStopped
        | SessionEventType::AgentSubagentBackgrounded
        | SessionEventType::AgentSubagentForegrounded
        | SessionEventType::AgentCommandEnded
        | SessionEventType::AgentQueueItemCreated
        | SessionEventType::AgentQueueItemAdmitted
        | SessionEventType::AgentQueueItemSuperseded
        | SessionEventType::AgentQueueItemCanceled
        | SessionEventType::AgentQueueItemNotDelivered
        | SessionEventType::AgentQueueItemHandedBack
        | SessionEventType::AgentInterventionRequested
        | SessionEventType::AgentInterventionAccepted
        | SessionEventType::AgentInterventionApplied
        | SessionEventType::AgentInterventionRejected
        | SessionEventType::AgentInterventionDegraded
        | SessionEventType::AgentInterventionExpired
        | SessionEventType::AgentInterventionFailed
        | SessionEventType::UserMessageSent
        | SessionEventType::UserMessageMoved
        | SessionEventType::QuestionAsked
        | SessionEventType::QuestionOpened
        | SessionEventType::QuestionCanceled
        | SessionEventType::QuestionWaitSettled
        | SessionEventType::ArtifactPublished
        | SessionEventType::GitSettled
        | SessionEventType::SessionCreated
        | SessionEventType::SessionActivated
        | SessionEventType::SessionArchived
        | SessionEventType::SessionReactivated
        | SessionEventType::SessionClosed
        | SessionEventType::SessionGoalUpdated
        | SessionEventType::SessionGoalCleared
        | SessionEventType::SessionProviderStatusReported
        | SessionEventType::SessionToolUpdated
        | SessionEventType::SessionExchangeEnded
        | SessionEventType::SessionNoticePosted
        | SessionEventType::SessionRenamed
        | SessionEventType::SessionPinned
        | SessionEventType::SessionUnpinned
        | SessionEventType::SessionMuted
        | SessionEventType::SessionUnmuted
        | SessionEventType::SessionConverted
        | SessionEventType::SessionSideQuestionAnswered
        | SessionEventType::SessionSpendLimitReached
        | SessionEventType::SessionRestoreCompleted
        | SessionEventType::SessionAdvisorChanged
        | SessionEventType::SessionOutputStyleChanged
        | SessionEventType::AgentProviderBindingChanged
        | SessionEventType::AgentProviderBindingChangeFailed
        | SessionEventType::WorkspacePreparing
        | SessionEventType::WorkspacePrepared
        | SessionEventType::WorkspaceRootLost
        | SessionEventType::WorkspaceArchived
        | SessionEventType::WorktreeCreated
        | SessionEventType::WorktreeBound
        | SessionEventType::WorktreeDirtied
        | SessionEventType::WorktreeCleaned
        | SessionEventType::WorktreeMerged
        | SessionEventType::WorktreeReopened
        | SessionEventType::WorktreeRetired
        | SessionEventType::RepoMountHealthChanged
        | SessionEventType::SessionBranchChanged
        | SessionEventType::SessionSweptToCheckout
        | SessionEventType::SessionPendingWorkingFolderChanged
        | SessionEventType::SessionWaitingChangesChanged
        | SessionEventType::SessionAddedFoldersChanged
        | SessionEventType::TerminalControlChanged
        | SessionEventType::CloudTaskCheckpointed
        | SessionEventType::CloudTaskUpdated
        | SessionEventType::ApprovalRequested
        | SessionEventType::ApprovalApproved
        | SessionEventType::ApprovalRejected
        | SessionEventType::ApprovalCanceled
        | SessionEventType::ApprovalRuleRemembered
        | SessionEventType::ApprovalRuleRevoked
        | SessionEventType::ApprovalReviewerDenied
        | SessionEventType::ApprovalDenialOverridden
        | SessionEventType::ApprovalReviewerFlagged
        | SessionEventType::PlanProposed
        | SessionEventType::PlanAccepted
        | SessionEventType::PlanHandedOff
        | SessionEventType::PlanKept
        | SessionEventType::PlanHoldEnded
        | SessionEventType::PlanHandOffCompleted
        | SessionEventType::PlanHandOffFailed
        | SessionEventType::UsageTokenCountRecorded
        | SessionEventType::UsageRunAttributed
        | SessionEventType::UsageCostUpdated
        | SessionEventType::UsageContextWindowUpdated
        | SessionEventType::UsageRateLimitUpdated
        | SessionEventType::UsageApiRequestRetried
        | SessionEventType::SessionContextCompacted
        | SessionEventType::AgentTurnRerouted
        | SessionEventType::DaemonRecoveryAttempted
        | SessionEventType::DaemonRecoverySucceeded
        | SessionEventType::DaemonRecoveryFailed
        | SessionEventType::SessionDamagedEventsSkipped
        | SessionEventType::AttentionMailAccountSignInCompleted
        | SessionEventType::RelayPinRefused
        | SessionEventType::SessionEventCompacted
        | SessionEventType::DaemonBackupCompleted
        | SessionEventType::DaemonBackupFailed
        | SessionEventType::DaemonBackupRestored
        | SessionEventType::AgentRunRejected
        | SessionEventType::McpServerSignInCompleted
        | SessionEventType::WorkflowVersionCreated
        | SessionEventType::WorkflowRunStarted
        | SessionEventType::WorkflowGateReached
        | SessionEventType::WorkflowRunFailed
        | SessionEventType::WorkflowRunCompleted
        | SessionEventType::WorkflowRunResumed
        | SessionEventType::WorkflowRunCanceled
        | SessionEventType::WorkflowRunCrashed
        | SessionEventType::WorkflowRunWaiting
        | SessionEventType::WorkflowRunStopped
        | SessionEventType::WorkflowRunDeleted
        | SessionEventType::WorkflowRunKeepChanged
        | SessionEventType::WorkflowChainRunJoined
        | SessionEventType::WorkflowScheduleArmed
        | SessionEventType::WorkflowScheduleFired
        | SessionEventType::WorkflowTriggerArmed
        | SessionEventType::WorkflowTriggerFired
        | SessionEventType::WorkflowResultsPosted
        | SessionEventType::WorkflowPhaseAdmitted
        | SessionEventType::WorkflowPhaseWaitingOnMemory
        | SessionEventType::WorkflowPhaseStarted
        | SessionEventType::WorkflowPhaseProgressed
        | SessionEventType::WorkflowPhaseCanceling
        | SessionEventType::WorkflowRunCanceling
        | SessionEventType::WorkflowRunFailing
        | SessionEventType::WorkflowPhaseFailed
        | SessionEventType::WorkflowPhaseRetried
        | SessionEventType::WorkflowPhaseSuspended
        | SessionEventType::WorkflowPhaseResumed
        | SessionEventType::WorkflowPhaseCompleted
        | SessionEventType::WorkflowStepStarted
        | SessionEventType::WorkflowStepCompleted
        | SessionEventType::WorkflowStepFailed
        | SessionEventType::WorkflowStepCanceled
        | SessionEventType::WorkflowStepStopped
        | SessionEventType::WorkflowStepSkipped
        | SessionEventType::WorkflowParallelJoinBranchesCanceled
        | SessionEventType::WorkflowGateResolved => None,
    }
}

/// The SQL of a session's activity, from the session id's SQL, its `last_run_outcome`'s and the
/// condition under which a plan's card waits on the person: such a session reads waiting too,
/// since no run waits on the plan. Each run read is an indexed lookup of the session's runs.
pub fn session_activity_sql(
    session_id_sql: &str,
    last_run_outcome_sql: &str,
    waiting_plan_sql: &str,
) -> String {
    let waiting = <&'static str>::from(SessionActivity::Waiting);
    let running = <&'static str>::from(SessionActivity::Running);
    format!(
        "CASE WHEN {} OR {waiting_plan_sql} THEN '{waiting}'
               WHEN {} THEN '{running}'
               ELSE {last_run_outcome_sql} END",
        is_any_run_in(session_id_sql, &WAITING_RUN_STATES),
        is_any_run_in(session_id_sql, &WORKING_RUN_STATES),
    )
}

// Whether any run of the session is in one of `states`, an indexed lookup of the session's runs.
fn is_any_run_in(session_id_sql: &str, states: &[RunState]) -> String {
    format!(
        "EXISTS (SELECT 1 FROM runs WHERE runs.session_id = {session_id_sql}
            AND runs.state IN ({}))",
        sql_list_of(states.iter().map(<&'static str>::from))
    )
}

/// What a run state change does to its session's `work_started_at`, written in the change's own
/// write after the run's row has taken the change.
#[derive(Debug)]
pub(crate) enum WorkStartMove {
    /// The run works: the work starts at the change unless it already started.
    Start,
    /// The run neither works nor waits: the work ends unless a run of the session still does.
    EndUnlessAnyRunLive,
}

impl WorkStartMove {
    /// The `sessions` assignment the move writes; a start's one `?` takes the change's stored time.
    pub(crate) fn assignment(&self) -> &'static str {
        match self {
            Self::Start => "work_started_at = COALESCE(work_started_at, ?)",
            Self::EndUnlessAnyRunLive => END_WORK_UNLESS_ANY_RUN_LIVE_SQL.as_str(),
        }
    }
}

// Keeps the start while any run of the session works or waits, else clears it.
static END_WORK_UNLESS_ANY_RUN_LIVE_SQL: LazyLock<String> = LazyLock::new(|| {
    let live_states: Vec<RunState> = WORKING_RUN_STATES
        .iter()
        .chain(WAITING_RUN_STATES.iter())
        .copied()
        .collect();
    format!(
        "work_started_at = CASE WHEN {} THEN work_started_at ELSE NULL END",
        is_any_run_in("sessions.id", &live_states)
    )
});

/// The move a run state change of `event_type` makes on its session's work start; `None` for a
/// run that moves to waiting on the person, which keeps the work as it stands.
pub(crate) fn work_start_move_of(event_type: RunStateEventType) -> Option<WorkStartMove> {
    let state = event_type.state();
    if WORKING_RUN_STATES.contains(&state) {
        Some(WorkStartMove::Start)
    } else if WAITING_RUN_STATES.contains(&state) {
        None
    } else {
        Some(WorkStartMove::EndUnlessAnyRunLive)
    }
}

/// The activity of each project session, a session being purged left out, which the project list
/// counts and tallies; its two reads are composed once.
pub struct ProjectSessionActivityReader {
    every: String,
    named: String,
}

impl ProjectSessionActivityReader {
    /// The reader, a session reading waiting while `plan_holds` has a plan of its waiting on the
    /// person, as the sessions list reads it.
    pub fn new(plan_holds: &dyn PlanHolds) -> Self {
        let project = <&'static str>::from(SessionShape::Project);
        let purge_requested = <&'static str>::from(SessionState::PurgeRequested);
        let facts_of = |sessions_sql: &str| {
            format!(
                "SELECT facts.project_id, facts.session_id, facts.activity
                   FROM (SELECT {} AS project_id, s.id AS session_id, {} AS activity
                           FROM {sessions_sql}
                          WHERE s.shape = '{project}' AND s.state <> '{purge_requested}') AS facts",
                session_project_sql("s.id"),
                session_activity_sql(
                    "s.id",
                    "s.last_run_outcome",
                    &plan_holds.waiting_plan_sql("s.id")
                ),
            )
        };
        Self {
            every: format!(
                "{} WHERE facts.project_id IS NOT NULL",
                facts_of("sessions AS s")
            ),
            // From the projects' side over their mounts' workspaces and their sessions' create
            // requests; each candidate's project is then read as for every project, so a session
            // whose newest workspace sits on another project's mount drops out.
            named: format!(
                "WITH named(project_id) AS (SELECT value FROM json_each(@project_ids)),
                      candidates(session_id) AS (
                        SELECT workspace.session_id FROM named
                          JOIN repo_mounts AS mount ON mount.project_id = named.project_id
                          JOIN workspaces AS workspace ON workspace.repo_mount_id = mount.id
                        UNION
                        SELECT request.session_id FROM named
                          JOIN session_create_requests AS request
                            ON request.project_id = named.project_id)
                 {} WHERE facts.project_id IN (SELECT project_id FROM named)",
                facts_of("candidates JOIN sessions AS s ON s.id = candidates.session_id")
            ),
        }
    }
}

impl ProjectSessionActivity for ProjectSessionActivityReader {
    fn read_session_facts(
        &self,
        reader: &Connection,
        project_ids: Option<&[ProjectId]>,
    ) -> rusqlite::Result<Vec<ProjectSessionFacts>> {
        match project_ids {
            None => reader
                .prepare_cached(&self.every)?
                .query_map([], project_session_facts_of)?
                .collect(),
            Some(project_ids) => {
                let project_ids =
                    serde_json::to_string(project_ids).expect("a list of ids serializes to JSON");
                reader
                    .prepare_cached(&self.named)?
                    .query_map(
                        named_params! { "@project_ids": project_ids },
                        project_session_facts_of,
                    )?
                    .collect()
            }
        }
    }
}

fn project_session_facts_of(row: &Row<'_>) -> rusqlite::Result<ProjectSessionFacts> {
    Ok(ProjectSessionFacts {
        project_id: text_column(row, 0, |text| ProjectId::new(&text))?,
        session_id: text_column(row, 1, |text| SessionId::new(&text))?,
        activity: text_column(row, 2, closed_word)?,
    })
}
