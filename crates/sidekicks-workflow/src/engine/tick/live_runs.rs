//! What the tick keeps of each run it drives between turns: the run's walk, what its steps
//! recorded, each of its steps still to settle with what its failure route reads and how it is
//! stopped, the waves of its steps winding down, how a failure stopped it, the approval asks
//! waiting on their pause points, the approval cards to withdraw once its write commits, and what
//! reached the run while it paused.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::wire::id::UuidTextForm;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::run::snapshot::{WorkflowRunEpoch, WorkflowRunPauseNumber};
use sidekicks_contracts::workflow::run::status::{WorkflowStepStatus, WorkflowWaitCause};
use sidekicks_contracts::workflow::run::step::events::WorkflowPhaseCancellationReason;
use sidekicks_contracts::workflow::run::step::record::{
    WorkflowPayloadRef, WorkflowStepKey, WorkflowStepSource,
};

use tokio_util::sync::CancellationToken;

use super::branch_cancellation::BranchWave;
use super::commit::{RunEnding, RunLiveStep, RunTurnCommit};
use super::dispatch::StepDispatch;
use super::run_status::{RunPersonWait, RunStepCounts};
use super::step_failure::RunStop;
use super::turns::{RunCancelIntake, RunCancelReply, RunResumeIntake};
use super::walk::{ReusedStepRecord, RunWalk, WalkReady};
use super::{ParkedAgentRun, RunScope, StepReport};
use crate::engine::deadlines::EngineDeadlines;
use crate::engine::event_record::{EngineDeadline, EngineDecision, RunEngineRecord};
use crate::engine::ports::StepAdmissionTicket;
use crate::engine::under_way::RunUnderWay;
use crate::engine::waits::OpenedPersonWait;
use crate::engine::waits::answers::PersonWaitIntake;
use crate::expressions::lineage::{StepKey, StepOutput, StepOutputs};
use crate::kinds::PersonAsk;
use crate::kinds::records::apply_run_variables;
use crate::runs::gate_resolution::RunEventKeys;

/// A run the tick drives: its scope, its record, its walk, each node's executions so far, the
/// values it set with
/// `Set variables`, its steps still to settle, the reports its last dispatch
/// answered, which open its next turn, its step counts and person-wait columns as its last write
/// left them, the waves of its steps winding down, how a failure stopped it and the ending it
/// decided, its approval pauses, and the cards of the approval waits its turn ended unanswered.
pub(crate) struct LiveRun {
    /// What the run's steps share.
    pub(crate) scope: Arc<RunScope>,
    /// The run's record in the engine's record.
    pub(crate) record: RunEngineRecord,
    /// The run's walk over its pinned version's graph.
    pub(crate) walk: RunWalk,
    /// Each node's executions so far, which a dispatched step's expressions read.
    pub(crate) outputs: StepOutputs,
    /// The values the run set with `Set variables`, shared with each snapshot that reads them.
    pub(crate) run_variables: Arc<Map<String, Value>>,
    /// The run's steps readied and not yet settled, by execution index, which no two steps of a
    /// run share.
    pub(crate) steps: HashMap<u64, LiveStep>,
    /// The reports the run's last dispatch answered, which the run's next turn writes before any
    /// report its drivers sent.
    pub(crate) next_batch: Vec<StepReport>,
    /// The run's step counts, which each turn's commit moves and answers.
    pub(crate) counts: RunStepCounts,
    /// The run's person-wait columns, which each turn's commit moves and answers.
    pub(crate) person_wait: RunPersonWait,
    /// The waves of the run's steps winding down, each settling together once its last member
    /// has settled.
    pub(crate) waves: Vec<BranchWave>,
    /// How a failure stopped the run, where one did: a stopped run starts nothing new.
    pub(crate) stop: Option<RunStop>,
    /// The ending a stop decided, written once none of the run's steps runs, is held, pending or
    /// waiting.
    pub(crate) ending: Option<RunEnding>,
    /// The steps a park canceled before they settled, in the order they were canceled,
    /// each kept in the walk for the Resume that runs it again.
    pub(crate) park_canceled: Vec<ParkCanceledStep>,
    /// The replies to the person's cancels of the run, sent once the write of its ending commits.
    pub(crate) cancel_replies: Vec<RunCancelReply>,
    /// Whether the run's turn armed or cleared a person wait's deadline, a parked step's resume or
    /// the run's cap, or took a late answer, so the deadline clock is read again once the turn's
    /// write commits.
    pub(crate) needs_deadline_read: bool,
    /// A step entered or left a chain wait, or came back still waiting on it.
    pub(crate) needs_chain_check: bool,
    /// The deadline arm and clear lines of the run's turn, each on its step or, for the run's
    /// cap, on none, recorded once its write commits.
    pub(crate) deadline_lines: Vec<(Option<WorkflowStepKey>, EngineDecision<'static>)>,
    /// The run's cap deadline as its last line armed it, `None` while none is armed.
    pub(crate) cap_at: Option<WireInstant>,
    /// A bound run must capture its checkout before any step of this execution runs.
    pub(crate) needs_start_point: bool,
    /// The run's current execution, 0 for its first.
    pub(crate) epoch: WorkflowRunEpoch,
    /// The number of approval suspensions in the run's current execution.
    pub(crate) approval_pauses: u64,
    /// The approval asks of the run's pause, each waiting on its point; all are asked once the
    /// last of their points ends.
    pub(crate) pausing: Vec<TurnAsk>,
    /// The approval waits the run's turn ended unanswered, each with its step, whose cards are
    /// withdrawn once the turn's write commits; a refused write drops them with the run.
    pub(crate) withdrawn_cards: Vec<(WorkflowStepKey, UuidTextForm)>,
    /// What reached the run while it paused, taken by the turn its last pause point's end opens.
    pub(crate) held: HeldTurn,
    /// Executions taken back on restart. Dispatch takes ownership of a stored agent run.
    /// An MCP step keeps its identity until settlement, across all of its item receipts.
    pub(crate) taken_back: HashSet<u64>,
    /// The run's hold as under way, let go when the tick drops the run, so the leftover sweep
    /// of a session reloaded beside it leaves what its turns reserve alone.
    _under_way: RunUnderWay,
}

/// What reached a pausing run, kept for the turn its last pause point's end opens, each list in
/// arrival order.
pub(crate) struct HeldTurn {
    /// The answers routed to the run, unreplied.
    pub(crate) answers: Vec<PersonWaitIntake>,
    /// The reports of the run's steps.
    pub(crate) reports: Vec<StepReport>,
    /// Dispatches deferred by a pause, or original tool attempts held until Resume.
    pub(crate) dispatches: Vec<WorkflowStepKey>,
    /// The person's cancels of the run, taken once the capture under way ends.
    pub(crate) cancels: Vec<RunCancelIntake>,
    /// The person's Resumes of the run, taken once the capture under way ends.
    pub(crate) resumes: Vec<RunResumeIntake>,
}

/// A step a park of its run canceled before it settled: what its next attempt reads.
pub(crate) struct ParkCanceledStep {
    /// The step canceled.
    pub(crate) step: WorkflowStepKey,
    /// Its input lists, which its next attempt reads again.
    pub(crate) inputs: Vec<Vec<WorkflowItem>>,
    /// Its input as its row stores it.
    pub(crate) input_ref: WorkflowPayloadRef,
}

/// A person wait a turn opened, asked once the turn's write commits: its step, the wait, what the
/// person is asked, the step's place at the memory gate, dropped once the ask returns, and whether
/// an approval's pause point has ended, so the ask raises its card.
pub(crate) struct TurnAsk {
    /// The step that waits.
    pub(crate) step: WorkflowStepKey,
    /// The wait the turn opened.
    pub(crate) opened: OpenedPersonWait,
    /// What the person is asked.
    pub(crate) ask: PersonAsk,
    /// The step's place at the memory gate, held until the ask returns.
    pub(crate) admission: Option<Arc<dyn StepAdmissionTicket>>,
    /// The approval's pending snapshot point. Cleared when its capture ends.
    pub(crate) pause_number: Option<WorkflowRunPauseNumber>,
}

/// A step of a live run readied and not yet settled: what its failure route and its next attempt
/// read, where it stands, which its next report moves the run's counts from, its place at the
/// memory gate, and how it is stopped.
pub(crate) struct LiveStep {
    /// The step.
    pub(crate) step: WorkflowStepKey,
    /// Its loop's run index, which its dispatch reads.
    pub(crate) run_index: u64,
    /// Where it stands.
    pub(crate) status: WorkflowStepStatus,
    /// What it waits on, while it is `waiting`.
    pub(crate) wait_cause: Option<WorkflowWaitCause>,
    /// The id of the person wait it waits on, which an answer names.
    pub(crate) wait_id: Option<UuidTextForm>,
    /// When its person wait gives up, where the wait has a deadline.
    pub(crate) wait_deadline_at: Option<WireInstant>,
    /// The feed of each main input slot in slot order.
    pub(crate) sources: Vec<Option<WorkflowStepSource>>,
    /// The input lists, one per input handle of its kind's spec.
    pub(crate) inputs: Vec<Vec<WorkflowItem>>,
    /// The input as its `pending` row stores it.
    pub(crate) input_ref: WorkflowPayloadRef,
    /// The sequence of the event whose write readied it.
    pub(crate) readying_sequence: SafeInt<0>,
    /// The instant of its hold's last report, `Some` only while the memory gate holds it.
    pub(crate) last_hold_report_at: Option<WireInstant>,
    /// Its dispatch's cancel, `None` until it is dispatched.
    pub(crate) cancel: Option<CancellationToken>,
    /// Whether it was asked to stop and is winding down, or the restart's sweep queued its cancel.
    pub(crate) is_winding_down: bool,
    /// The reason the tick canceled the step outside a running wave. The driver can
    /// report after Resume has already lifted the park that stopped it.
    pub(crate) held_cancellation: Option<WorkflowPhaseCancellationReason>,
    /// The agent run it waits on while its account is spent, kept for the account's resume and
    /// stopped when the step is canceled.
    pub(crate) parked_agent_run: Option<ParkedAgentRun>,
    /// When it resumes itself from its spent account's wait, where a resume is armed.
    pub(crate) resume_at: Option<WireInstant>,
}

impl LiveStep {
    /// A wave, the restart sweep or a merge has already decided this cancel. A sibling
    /// park cannot take the step back or change its cause.
    pub(super) fn has_final_cancel(&self) -> bool {
        self.is_winding_down
            || self.held_cancellation == Some(WorkflowPhaseCancellationReason::MergeFirstToArrive)
    }

    /// The step `ready`, `pending` and undispatched, on `inputs`, stored as `input_ref`, readied by
    /// the write of the event at `readying_sequence`.
    pub(crate) fn readied(
        ready: WalkReady,
        inputs: Vec<Vec<WorkflowItem>>,
        input_ref: WorkflowPayloadRef,
        readying_sequence: SafeInt<0>,
    ) -> Self {
        Self {
            step: ready.step,
            run_index: ready.run_index,
            status: WorkflowStepStatus::Pending,
            wait_cause: None,
            wait_id: None,
            wait_deadline_at: None,
            sources: ready.sources,
            inputs,
            input_ref,
            readying_sequence,
            last_hold_report_at: None,
            cancel: None,
            is_winding_down: false,
            held_cancellation: None,
            parked_agent_run: None,
            resume_at: None,
        }
    }
}

impl LiveRun {
    /// Makes a reused step's data visible to later steps as the walk reaches it.
    pub(crate) fn record_reused_step(
        &mut self,
        step: &WorkflowStepKey,
        sources: &[Option<WorkflowStepSource>],
        reused: &mut ReusedStepRecord,
    ) {
        apply_run_variables(
            &mut self.run_variables,
            std::mem::take(&mut reused.run_variables),
        );
        self.outputs.record(
            StepKey {
                node_id: step.node_id.clone(),
                execution_index: step.execution_index.get(),
            },
            StepOutput {
                sources: sources.to_vec(),
                outputs: std::mem::take(&mut reused.outputs),
            },
        );
    }

    /// Decides `ending` for the run where none is decided yet, recorded at `at` in `commit`, so a
    /// restart finishes the run on it; an ending already decided stands.
    pub(crate) fn decide_ending(
        &mut self,
        ending: RunEnding,
        commit: &mut RunTurnCommit,
        at: &WireInstant,
    ) {
        if self.ending.is_none() {
            commit.stopping(&ending, at);
            self.ending = Some(ending);
        }
    }

    /// Why the run's stop cancels its other steps: the person's cancel where the run's ending is
    /// one, a sibling the daemon's stop cut where only stopped steps park the run, else a
    /// sibling's failure.
    pub(crate) fn stop_cancellation_reason(&self) -> WorkflowPhaseCancellationReason {
        let has_status = |status| {
            self.steps
                .values()
                .any(|live_step| live_step.status == status)
        };
        if matches!(self.ending, Some(RunEnding::Canceled { .. })) {
            WorkflowPhaseCancellationReason::RunCanceled
        } else if self.ending.is_none()
            && has_status(WorkflowStepStatus::Stopped)
            && !has_status(WorkflowStepStatus::Failed)
        {
            WorkflowPhaseCancellationReason::SiblingStopped
        } else {
            WorkflowPhaseCancellationReason::SiblingFailure
        }
    }

    /// The run of `scope` before any step, on `walk`, recording through `record`, held as under
    /// way by `under_way` until the tick drops it.
    pub(crate) fn new(
        scope: Arc<RunScope>,
        walk: RunWalk,
        record: RunEngineRecord,
        under_way: RunUnderWay,
    ) -> Self {
        let outputs = StepOutputs::new(
            scope
                .nodes
                .values()
                .map(|node| (node.id.clone(), node.name.as_str().to_owned())),
        );
        Self {
            walk,
            needs_start_point: scope.is_bound,
            scope,
            record,
            outputs,
            run_variables: Arc::new(Map::new()),
            steps: HashMap::new(),
            next_batch: Vec::new(),
            counts: RunStepCounts::default(),
            person_wait: RunPersonWait::default(),
            waves: Vec::new(),
            stop: None,
            ending: None,
            park_canceled: Vec::new(),
            cancel_replies: Vec::new(),
            needs_chain_check: false,
            needs_deadline_read: false,
            deadline_lines: Vec::new(),
            cap_at: None,
            epoch: WorkflowRunEpoch(SafeInt::ZERO),
            approval_pauses: 0,
            pausing: Vec::new(),
            withdrawn_cards: Vec::new(),
            held: HeldTurn {
                answers: Vec::new(),
                reports: Vec::new(),
                dispatches: Vec::new(),
                cancels: Vec::new(),
                resumes: Vec::new(),
            },
            taken_back: HashSet::new(),
            _under_way: under_way,
        }
    }

    /// Whether a step's failure or the daemon's stop parked the run, waiting on Resume, with its
    /// ending undecided.
    pub(crate) fn is_parked(&self) -> bool {
        self.stop == Some(RunStop::Park) && self.ending.is_none()
    }

    /// Only a sibling park owns a rerun. Its cancel may settle after Resume or after
    /// an ending has superseded the park.
    pub(super) fn canceled_by_park(&self, reason: Option<WorkflowPhaseCancellationReason>) -> bool {
        self.ending.is_none()
            && matches!(
                reason,
                Some(
                    WorkflowPhaseCancellationReason::SiblingFailure
                        | WorkflowPhaseCancellationReason::SiblingStopped
                )
            )
    }

    /// A recovered tool keeps its original execution index until settlement. Finishing its
    /// row on a sibling park would erase its saved answers and let Resume issue a new call.
    pub(super) fn awaits_tool_recovery(&self, step: &WorkflowStepKey) -> bool {
        let index = step.execution_index.get();
        self.taken_back.contains(&index)
            && self.scope.is_mcp_step(step)
            && self.steps.get(&index).is_some_and(|attempt| {
                !attempt.has_final_cancel()
                    && matches!(
                        attempt.status,
                        WorkflowStepStatus::Running | WorkflowStepStatus::Pending
                    )
            })
    }

    /// Stop a recovered tool's work on a sibling park. Its driver still owns the attempt
    /// until it reports, even if a Resume arrives first. A queued result can still settle.
    pub(super) fn park_recovering_tool(
        &mut self,
        step: &WorkflowStepKey,
        reason: WorkflowPhaseCancellationReason,
    ) -> bool {
        if !self.awaits_tool_recovery(step) {
            return false;
        }
        let attempt = self
            .steps
            .get_mut(&step.execution_index.get())
            .expect("a recovering tool is live");
        if let Some(cancel) = &attempt.cancel
            && !cancel.is_cancelled()
        {
            attempt.held_cancellation = Some(reason);
            cancel.cancel();
        }
        true
    }

    /// Return a driver canceled by the park to the held queue with its receipt keys intact.
    /// Ending the run or losing a merge still settles the cancel.
    pub(super) fn hold_interrupted_tool(&mut self, step: &WorkflowStepKey) -> bool {
        let index = step.execution_index.get();
        if !self.awaits_tool_recovery(step)
            || !self.canceled_by_park(self.steps[&index].held_cancellation)
        {
            return false;
        }
        let attempt = self
            .steps
            .get_mut(&index)
            .expect("a recovering tool is live");
        attempt.held_cancellation = None;
        attempt.cancel = None;
        self.held.dispatches.push(step.clone());
        true
    }

    /// Numbers approvals in suspension order, even when a later report in the turn cancels the
    /// wait before it can raise a card. Replay sees the same suspensions in the same order.
    pub(crate) fn number_pause(&mut self, ask: &PersonAsk) -> Option<WorkflowRunPauseNumber> {
        matches!(ask, PersonAsk::Approval { .. }).then(|| {
            self.approval_pauses += 1;
            WorkflowRunPauseNumber(
                SafeInt::new(self.approval_pauses).expect("a run's pause count is a safe integer"),
            )
        })
    }

    /// The first point still owed. Recovered waits can arrive in step order instead of
    /// suspension order, so the original approval number decides which point goes next.
    pub(crate) fn next_pause_point(&self) -> Option<(&TurnAsk, WorkflowRunPauseNumber)> {
        self.pausing
            .iter()
            .filter_map(|ask| ask.pause_number.map(|number| (ask, number)))
            .min_by_key(|(_, number)| number.0.get())
    }

    /// Moves the live step at `execution_index` to `status`, waiting on `wait_cause` where it
    /// waits, as the turn's commit moved its row; the step leaves any wait it held, whose deadline
    /// or armed resume is cleared.
    pub(crate) fn move_step(
        &mut self,
        execution_index: u64,
        status: WorkflowStepStatus,
        wait_cause: Option<WorkflowWaitCause>,
    ) {
        let live_step = self
            .steps
            .get_mut(&execution_index)
            .expect("a step the turn moved is live");
        live_step.status = status;
        if status == WorkflowStepStatus::Waiting {
            live_step.held_cancellation = None;
        }
        if matches!(
            status,
            WorkflowStepStatus::Failed | WorkflowStepStatus::Stopped
        ) {
            self.taken_back.remove(&execution_index);
        }
        live_step.wait_cause = wait_cause;
        let cleared = leave_wait(live_step);
        self.clear_deadline(cleared);
    }

    /// Moves the live step at `execution_index` to `waiting` on the person wait `opened`, as the
    /// turn's commit stored it, its deadline armed where it has one.
    pub(crate) fn wait_on_person(&mut self, execution_index: u64, opened: &OpenedPersonWait) {
        self.move_step(
            execution_index,
            WorkflowStepStatus::Waiting,
            Some(opened.cause),
        );
        let live_step = self
            .steps
            .get_mut(&execution_index)
            .expect("a step the turn moved is live");
        live_step.wait_id = Some(opened.wait_id);
        live_step.wait_deadline_at.clone_from(&opened.deadline_at);
        if let Some(deadline_at) = &opened.deadline_at {
            let armed = EngineDecision::DeadlineArmed {
                deadline: EngineDeadline::Wait {
                    wait_id: opened.wait_id,
                },
                at: deadline_at.clone(),
            };
            self.deadline_lines
                .push((Some(live_step.step.clone()), armed));
            self.needs_deadline_read = true;
        }
    }

    /// Moves the run's cap to where `deadlines` puts it now, or clears it once `is_ended`: a cap
    /// that moved clears its old line and arms its new one, and queues the clock's read.
    pub(crate) fn follow_cap(&mut self, deadlines: &EngineDeadlines, is_ended: bool) {
        let cap_at = if is_ended {
            None
        } else {
            deadlines.cap_deadline(self.scope.run_started_at, &self.person_wait)
        };
        if cap_at == self.cap_at {
            return;
        }
        if let Some(at) = self.cap_at.take() {
            let cleared = EngineDecision::DeadlineCleared {
                deadline: EngineDeadline::Cap,
                at,
            };
            self.deadline_lines.push((None, cleared));
        }
        if let Some(at) = cap_at.clone() {
            let armed = EngineDecision::DeadlineArmed {
                deadline: EngineDeadline::Cap,
                at,
            };
            self.deadline_lines.push((None, armed));
        }
        self.cap_at = cap_at;
        self.needs_deadline_read = true;
    }

    /// Moves the live step at `execution_index` to `waiting` on its spent account, as the turn's
    /// commit stored it, keeping its agent `run` for the resume and arming its `resume_at` where
    /// one is set.
    pub(crate) fn wait_on_account(
        &mut self,
        execution_index: u64,
        parked: ParkedAgentRun,
        resume_at: Option<WireInstant>,
    ) {
        self.move_step(
            execution_index,
            WorkflowStepStatus::Waiting,
            Some(WorkflowWaitCause::Account),
        );
        let live_step = self
            .steps
            .get_mut(&execution_index)
            .expect("a step the turn moved is live");
        live_step.parked_agent_run = Some(parked);
        self.arm_resume(execution_index, resume_at);
    }

    /// Records a timed resume for an account or a timer and asks the durable clock to read it.
    pub(crate) fn arm_resume(&mut self, execution_index: u64, resume_at: Option<WireInstant>) {
        let live_step = self
            .steps
            .get_mut(&execution_index)
            .expect("a waiting step is live");
        live_step.resume_at.clone_from(&resume_at);
        if let Some(at) = resume_at {
            let armed = EngineDecision::DeadlineArmed {
                deadline: EngineDeadline::ResumeAt,
                at,
            };
            self.deadline_lines
                .push((Some(live_step.step.clone()), armed));
            self.needs_deadline_read = true;
        }
    }

    /// Takes `step`, canceled before it settled, out of the walk so it feeds nothing; a run parked
    /// keeps it there instead, with its `inputs` stored as `input_ref`, for the Resume
    /// that runs it again.
    pub(crate) fn leave_walk(
        &mut self,
        step: &WorkflowStepKey,
        inputs: &[Vec<WorkflowItem>],
        input_ref: &WorkflowPayloadRef,
    ) {
        if self.is_parked() {
            self.park_canceled.push(ParkCanceledStep {
                step: step.clone(),
                inputs: inputs.to_vec(),
                input_ref: input_ref.clone(),
            });
        } else {
            self.walk.drop_step(step);
        }
    }

    /// Stops the agent run `step` made before the daemon stopped, where the restart took the step
    /// back and it settles before any dispatch.
    pub(crate) async fn stop_taken_back(
        &mut self,
        dispatch: &StepDispatch,
        step: &WorkflowStepKey,
    ) {
        if self.taken_back.remove(&step.execution_index.get()) && !self.scope.is_mcp_step(step) {
            dispatch.stop_stored_run(&self.record, step).await;
        }
    }

    /// Takes the live step at `execution_index` out of the run, `None` where none is live; the
    /// step leaves any person wait it held, whose deadline is cleared.
    pub(crate) fn remove_step(&mut self, execution_index: u64) -> Option<LiveStep> {
        let mut removed = self.steps.remove(&execution_index)?;
        self.taken_back.remove(&execution_index);
        let cleared = leave_wait(&mut removed);
        self.clear_deadline(cleared);
        Some(removed)
    }

    // Queues the clear line of a deadline a step left, where it held one.
    fn clear_deadline(&mut self, cleared: Option<(WorkflowStepKey, EngineDecision<'static>)>) {
        if let Some((step, line)) = cleared {
            self.deadline_lines.push((Some(step), line));
            self.needs_deadline_read = true;
        }
    }

    /// The session, definition and version the run's events name.
    pub(crate) fn event_keys(&self) -> RunEventKeys {
        RunEventKeys {
            session_id: self.scope.session_id,
            definition_id: self.scope.workflow_id,
            workflow_version_id: self.scope.workflow_version_id,
        }
    }

    /// The run's live steps as a resumption point reads them.
    pub(crate) fn live_steps(&self) -> impl Iterator<Item = RunLiveStep<'_>> {
        self.steps.values().map(|live_step| RunLiveStep {
            step: &live_step.step,
            status: live_step.status,
            wait_cause: live_step.wait_cause,
        })
    }
}

// Takes `live_step` out of its wait, answering the clear line of the person wait's deadline or
// the account wait's armed resume it held.
fn leave_wait(live_step: &mut LiveStep) -> Option<(WorkflowStepKey, EngineDecision<'static>)> {
    let wait_id = live_step.wait_id.take();
    let deadline_at = live_step.wait_deadline_at.take();
    let resume_at = live_step.resume_at.take();
    let (deadline, at) = match (wait_id, deadline_at, resume_at) {
        (Some(wait_id), Some(at), _) => (EngineDeadline::Wait { wait_id }, at),
        (_, _, Some(at)) => (EngineDeadline::ResumeAt, at),
        _ => return None,
    };
    let cleared = EngineDecision::DeadlineCleared { deadline, at };
    Some((live_step.step.clone(), cleared))
}
