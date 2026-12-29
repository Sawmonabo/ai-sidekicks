//! A helper that ended can be started again inside the same process, by a `SendMessage` the lead
//! or another helper sent it, or by Claude Code itself after a worker restart, which names the
//! call that started the helper's newest own run. The stream keeps each helper's newest own run
//! with the run it went beneath, and each `SendMessage` call read with the run it was read on, so
//! a resume goes beneath the run that sent its message, else beneath its previous own run's
//! parent. A resume naming a call not read yet is parked: the call, once read, delivers it beneath
//! its own run; the helper's next frame or its end, if first, delivers it beneath the run a first
//! start takes, and the call then moves the child run beneath its own run once. All of it lives in
//! the session's stream and goes with it; the calls and the moves still owed go as the lead's next
//! turn opens.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_provider::run::delivery::{InboundDelivery, InboundOutcome, LateEventAbsorbReason};
use sidekicks_provider::thread_frame_router::{SubagentLifecycleEmission, ThreadFrameRoute};

use super::{ClaudeDeliveryStream, ClaudeSessionStream, bound};
use crate::delivery::mcp_tasks::ClaudeTaskRun;
use crate::delivery::messages::ClaudeMessageFrame;
use crate::delivery::system::ClaudeHelperEnd;
use crate::event_normalizer::{ClaudeSubagentLifecycleSignal, ClaudeWireFrameKind};
use crate::hooks::registration::CLAUDE_MESSAGE_TOOL_NAME;
use crate::run::routes::{ClaudeBoundRun, ClaudeChildRunRoute, ClaudeRunRoute, ClaudeRunRoutes};
use crate::session::arrivals::ClaudeTurnAtRead;

/// A session's helpers as their resumes read them: each helper's newest own run, by agent id;
/// each `SendMessage` call read since the lead's turn opened, by call id, with the run it was read
/// on; each resume parked for its call, by agent id; and each move a call still owes a child run,
/// by call id.
#[derive(Debug, Default)]
pub(crate) struct ClaudeHelperResumes {
    /// Each helper's newest own run, by agent id.
    helpers: HashMap<String, ClaudeHelperRecord>,
    /// Each `SendMessage` call read and not yet taken by a resume, with the run it was read on.
    message_calls: HashMap<String, ClaudeBoundRun>,
    /// Each resume whose call is not read yet, by agent id.
    parked_starts: HashMap<String, ClaudeParkedStart>,
    /// Each child run a parked resume was given before its call was read, by that call's id.
    pending_corrections: HashMap<String, ClaudePendingCorrection>,
}

/// A helper's newest own run.
#[derive(Debug)]
struct ClaudeHelperRecord {
    role: Option<String>,
    model: Option<ProviderToken>,
    // A resume can reuse the run id. An ordinary end still admits a late receipt.
    invocation: Option<Arc<()>>,
    /// A refused setup absorbs the invocation and must not accept its counters.
    is_refused: bool,
    /// The call its start named.
    start_call_id: Option<String>,
    /// The run.
    run_id: RunId,
    /// The run it went beneath.
    parent: ClaudeBoundRun,
    /// Whether it ended interrupted.
    is_interrupted: bool,
    /// Only a numbered completion can identify the notification that starts a later turn.
    notification: ClaudeTaskRun,
}

/// What a resumed helper's start reads of its helper: the run its call names, where the call is
/// read or names the helper's newest own start, whether it waits for a call not read yet, and the
/// helper's previous own run where it ended interrupted.
#[derive(Debug)]
pub(super) struct ClaudeHelperResume {
    /// Role from the first start when a resume names only the helper.
    pub(super) role: Option<String>,
    /// The model supplied to the helper's original Agent call.
    pub(super) model: Option<ProviderToken>,
    /// The run that sent the resuming message, else the previous own run's parent for a resume
    /// naming that run's start; `None` when the call is not read, or its run can carry no start.
    pub(super) carrier: Option<ClaudeBoundRun>,
    /// Whether it names a call that is neither read nor the newest own start's, so it is parked.
    pub(super) is_awaiting_call: bool,
    /// The previous own run and the run it went beneath, where it ended interrupted.
    interrupted: Option<(RunId, RunId)>,
}

/// Which run may receive the helper invocation Claude Code already started.
pub(super) enum ClaudeHelperStart {
    Running(RunId),
    New,
    Refused,
    BeforeCut,
}

/// A resumed helper's start parked until the call it names is read, or the helper's next frame or
/// its end comes first.
#[derive(Debug)]
pub(super) struct ClaudeParkedStart {
    /// The helper's id as the transcript holds it.
    pub(super) subagent_id: SubagentId,
    /// The start, which names the call it waits for.
    pub(super) emission: SubagentLifecycleEmission,
    /// The lifecycle signal its frame carried.
    pub(super) signal: Option<ClaudeSubagentLifecycleSignal>,
    /// The lead run that held the turn as it was read.
    pub(super) lead_at_read: Option<ClaudeBoundRun>,
}

/// A resumed helper's child run delivered before the call naming it was read, which that call
/// moves beneath its own run once.
#[derive(Debug)]
struct ClaudePendingCorrection {
    /// The helper's agent id.
    agent_id: String,
    /// The child run its start was given.
    child_run_id: RunId,
    /// The run that start went beneath.
    carrier: ClaudeBoundRun,
}

impl ClaudeSessionStream {
    /// The invocation of this helper, and the model its Agent call selected.
    pub(crate) fn helper_interrupt(
        &self,
        agent_id: &str,
        run_id: RunId,
    ) -> Option<(Weak<()>, Option<ProviderToken>)> {
        let readings = self.lock();
        let record = readings.helper_resumes.helpers.get(agent_id)?;
        if record.run_id != run_id {
            return None;
        }
        Some((
            Arc::downgrade(record.invocation.as_ref()?),
            record.model.clone(),
        ))
    }
}

impl ClaudeHelperResumes {
    /// The resume of the helper `agent_id` started under the call `call_id`, or `None` for a
    /// helper with no own run yet. A `SendMessage` call it names is taken; a run that has ended,
    /// as the routes read it, or the session's `continuable_run`, whose turn ended interrupted,
    /// carries nothing.
    pub(super) fn resume_of(
        &mut self,
        routes: &ClaudeRunRoutes,
        continuable_run: Option<RunId>,
        agent_id: &str,
        call_id: Option<&str>,
    ) -> Option<ClaudeHelperResume> {
        let record = self.helpers.get_mut(agent_id)?;
        // The next invocation starts now, even if its carrier is still unknown.
        record.invocation = None;
        let call_run = call_id.and_then(|call_id| self.message_calls.remove(call_id));
        let is_start_call = call_id.is_some() && call_id == record.start_call_id.as_deref();
        let is_awaiting_call = call_id.is_some() && call_run.is_none() && !is_start_call;
        let carrier = call_run.or_else(|| is_start_call.then(|| record.parent.clone()));
        Some(record.resume(routes, continuable_run, carrier, is_awaiting_call))
    }

    /// Parks a resume whose call is not read yet.
    pub(super) fn park(&mut self, start: ClaudeParkedStart) {
        self.parked_starts
            .insert(start.emission.subagent_id.clone(), start);
    }

    /// Record the helper's latest accepted start and its carrier.
    pub(super) fn record_start(
        &mut self,
        start_call_id: Option<&str>,
        run_id: RunId,
        route: &ClaudeChildRunRoute,
        model: Option<ProviderToken>,
    ) {
        self.helpers.insert(
            route.agent_id.as_str().to_owned(),
            ClaudeHelperRecord {
                role: route.role.clone(),
                model,
                is_refused: route.is_refused,
                invocation: Some(Arc::new(())),
                start_call_id: start_call_id.map(str::to_owned),
                run_id,
                parent: ClaudeBoundRun {
                    run_id: route.parent_run_id,
                    binding_id: route.binding_id.clone(),
                },
                is_interrupted: false,
                notification: ClaudeTaskRun::default(),
            },
        );
    }

    /// A final Agent result can follow the notification that retired the live route.
    /// A refused, parked or superseded invocation has no eligible carrier.
    pub(super) fn progress_target(&self, agent_id: &str) -> Option<(RunId, ClaudeBoundRun)> {
        let record = self.helpers.get(agent_id)?;
        (record.invocation.is_some() && !record.is_refused)
            .then(|| (record.run_id, record.parent.clone()))
    }

    /// Records how the helper `agent_id`'s own run `run_id` ended, where it is still the newest.
    pub(super) fn record_end(
        &mut self,
        agent_id: &str,
        run_id: RunId,
        is_interrupted: bool,
        completed: bool,
        end: ClaudeHelperEnd<'_>,
    ) {
        if let Some(record) = self.helpers.get_mut(agent_id)
            && record.run_id == run_id
        {
            record.is_interrupted = is_interrupted;
            if completed && !is_interrupted && !record.is_refused {
                // The router matched the task and call before either form of end retired it.
                record.notification = match end {
                    ClaudeHelperEnd::Notification(task) => ClaudeTaskRun::new(task.run_id()),
                    ClaudeHelperEnd::Confirmed(end) => end.run.clone(),
                    ClaudeHelperEnd::Replaced(_) => ClaudeTaskRun::default(),
                };
            }
            // A late interrupt receipt can outlive an ordinary end, never a new start.
            if matches!(end, ClaudeHelperEnd::Replaced(_)) {
                record.invocation = None;
            }
        }
    }

    /// A notification's origin identifies one native task invocation, never just a task.
    /// A parked restart invalidates the previous invocation before its replacement binds.
    pub(super) fn take_notification(&mut self, run_id: &str) -> Option<RunId> {
        let mut matches = self
            .helpers
            .values_mut()
            .filter(|record| record.notification.matches(run_id));
        let record = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        record.notification = ClaudeTaskRun::default();
        record.invocation.as_ref().map(|_| record.run_id)
    }

    /// Forgets the `SendMessage` calls read and the moves still owed to calls not read, as the
    /// lead's next turn opens.
    pub(crate) fn clear_message_calls(&mut self) {
        self.message_calls.clear();
        self.pending_corrections.clear();
    }

    // Moves the helper `agent_id`'s newest own run `run_id` beneath `parent`, where it is still the
    // newest.
    fn record_parent(&mut self, agent_id: &str, run_id: RunId, parent: ClaudeBoundRun) {
        if let Some(record) = self.helpers.get_mut(agent_id)
            && record.run_id == run_id
        {
            record.parent = parent;
        }
    }

    // Takes the `SendMessage` calls `message` starts, read on `call_run`: answers the starts parked
    // for them and the moves they owe, and records each other call for a later resume.
    fn take_message_calls(
        &mut self,
        message: &ClaudeMessageFrame,
        call_run: &ClaudeBoundRun,
    ) -> (Vec<ClaudeParkedStart>, Vec<ClaudePendingCorrection>) {
        let mut parked_starts = Vec::new();
        let mut corrections = Vec::new();
        for call_id in message_call_ids(message) {
            if let Some(parked) = self.take_parked_for_call(call_id) {
                parked_starts.push(parked);
            } else if let Some(correction) = self.pending_corrections.remove(call_id) {
                corrections.push(correction);
            } else {
                self.message_calls
                    .insert(call_id.to_owned(), call_run.clone());
            }
        }
        (parked_starts, corrections)
    }

    // Takes the start parked for the call `call_id`.
    fn take_parked_for_call(&mut self, call_id: &str) -> Option<ClaudeParkedStart> {
        self.parked_starts
            .extract_if(|_, parked| parked.emission.parent_tool_call_id.as_deref() == Some(call_id))
            .next()
            .map(|(_, parked)| parked)
    }
}

impl ClaudeHelperResume {
    /// The helper's previous own run, where it ended interrupted beneath `carrier_run_id`, so the
    /// resume continues it.
    pub(super) fn interrupted_run_beneath(&self, carrier_run_id: RunId) -> Option<RunId> {
        self.interrupted
            .filter(|(_, parent_run_id)| *parent_run_id == carrier_run_id)
            .map(|(run_id, _)| run_id)
    }
}

impl ClaudeHelperRecord {
    // Its helper's resume beneath `carrier`, where that run can still carry a start;
    // `continuable_run` is the session's run whose turn ended interrupted.
    fn resume(
        &self,
        routes: &ClaudeRunRoutes,
        continuable_run: Option<RunId>,
        carrier: Option<ClaudeBoundRun>,
        is_awaiting_call: bool,
    ) -> ClaudeHelperResume {
        ClaudeHelperResume {
            role: self.role.clone(),
            model: self.model.clone(),
            carrier: carrier.filter(|carrier| can_carry(routes, continuable_run, carrier.run_id)),
            is_awaiting_call,
            interrupted: self
                .is_interrupted
                .then_some((self.run_id, self.parent.run_id)),
        }
    }
}

impl ClaudeDeliveryStream {
    // Reads a frame for the helpers' resumes. A helper's own frame first delivers its parked
    // start. Each `SendMessage` call an assistant frame of `kind` starts is read on the bound run
    // of the helper whose frame it is, else the lead run that held the turn as the frame was read:
    // it delivers the start parked for it beneath that run, moves the child run a start delivered
    // before it went beneath another run, or else is recorded for a later resume. A call read on
    // no run does none of these.
    pub(super) async fn read_resume_frame(
        &self,
        session: &ClaudeSessionStream,
        kind: &ClaudeWireFrameKind,
        route: &ThreadFrameRoute,
        message: Option<&ClaudeMessageFrame>,
        turn_at_read: &ClaudeTurnAtRead,
    ) {
        let helper_id = if let ThreadFrameRoute::ChildTranscript { child_thread_id } = route {
            Some(child_thread_id.as_str())
        } else {
            None
        };
        if let Some(helper_id) = helper_id {
            self.flush_parked_start(session, helper_id).await;
        }
        let (ClaudeWireFrameKind::Assistant, Some(message)) = (kind, message) else {
            return;
        };
        if message_call_ids(message).next().is_none() {
            return;
        }
        let Some(call_run) = helper_id
            .and_then(|helper_id| self.helper_run(session, helper_id))
            .or_else(|| turn_at_read.lead.clone())
        else {
            return;
        };
        let (parked_starts, corrections) = session
            .lock()
            .helper_resumes
            .take_message_calls(message, &call_run);
        for parked in parked_starts {
            self.deliver_parked_start(session, parked, Some(call_run.clone()))
                .await;
        }
        for correction in corrections {
            self.correct_helper_parent(session, correction, &call_run)
                .await;
        }
    }

    // Delivers the start parked for the helper `agent_id`, if one waits, beneath the run a first
    // start takes now, keeping the move its call owes.
    pub(super) async fn flush_parked_start(&self, session: &ClaudeSessionStream, agent_id: &str) {
        let parked = session.lock().helper_resumes.parked_starts.remove(agent_id);
        if let Some(parked) = parked {
            self.deliver_parked_start(session, parked, None).await;
        }
    }

    // A concurrent resume can have admitted this run already. Only a final end leaves
    // the new invocation needing a fresh run. Dispatch records any failed admission.
    pub(super) async fn continue_helper_run(
        &self,
        session: &ClaudeSessionStream,
        carrier: &ClaudeBoundRun,
        run_id: RunId,
    ) -> ClaudeHelperStart {
        let delivery = InboundDelivery::RunContinued {
            binding: bound(&ClaudeBoundRun {
                run_id,
                binding_id: carrier.binding_id.clone(),
            }),
            run_id,
        };
        let outcome = self
            .send(session, delivery, Some("system/task_started"))
            .await;
        match outcome {
            Some(
                InboundOutcome::Transitioned {
                    state: RunState::Running,
                }
                | InboundOutcome::Absorbed {
                    reason: LateEventAbsorbReason::RunResumed,
                },
            ) => ClaudeHelperStart::Running(run_id),
            Some(InboundOutcome::Absorbed {
                reason: LateEventAbsorbReason::RunEnded,
            }) => ClaudeHelperStart::New,
            Some(InboundOutcome::Absorbed {
                reason: LateEventAbsorbReason::BeforeCut,
            }) => ClaudeHelperStart::BeforeCut,
            None
            | Some(
                InboundOutcome::Transitioned { .. }
                | InboundOutcome::ChildRunStarted { .. }
                | InboundOutcome::ChildRunRefused { .. }
                | InboundOutcome::TurnOpened
                | InboundOutcome::Published
                | InboundOutcome::AskAdmitted
                | InboundOutcome::Appended { .. }
                | InboundOutcome::AppendedStamped { .. }
                | InboundOutcome::NotSentByPerson,
            ) => ClaudeHelperStart::Refused,
        }
    }

    // Delivers a parked start beneath `call_run`, the run that read its call, where that run can
    // still carry it, else beneath the run a first start takes, under the lead holding the turn
    // now, else the one that held it as the start was read. A start delivered before its call was
    // read keeps the move that call owes its child run.
    async fn deliver_parked_start(
        &self,
        session: &ClaudeSessionStream,
        parked: ClaudeParkedStart,
        call_run: Option<ClaudeBoundRun>,
    ) {
        let ClaudeParkedStart {
            subagent_id,
            emission,
            signal,
            lead_at_read,
        } = parked;
        let routes = &self.dependencies.routes;
        let turn_lead = routes.lead_run_on(session.session_id).or(lead_at_read);
        let is_before_call = call_run.is_none();
        let resume = {
            let readings = session.lock();
            let continuable_run = readings.continuable_run.map(|(run_id, _)| run_id);
            readings
                .helper_resumes
                .helpers
                .get(&emission.subagent_id)
                .map(|record| record.resume(routes, continuable_run, call_run, false))
        };
        let started = self
            .start_helper(
                session,
                turn_lead.as_ref(),
                resume.as_ref(),
                signal.as_ref(),
                &emission,
                subagent_id,
            )
            .await;
        if is_before_call
            && let Some((child_run_id, carrier)) = started
            && let Some(call_id) = emission.parent_tool_call_id
        {
            session.lock().helper_resumes.pending_corrections.insert(
                call_id,
                ClaudePendingCorrection {
                    agent_id: emission.subagent_id,
                    child_run_id,
                    carrier,
                },
            );
        }
    }

    // Moves the child run a resume was given before its call was read beneath `call_run`, the run
    // that read the call, where that run is not the one it went beneath. Once the engine wrote the
    // move, the helper's route and its newest own run go beneath `call_run`, so its end row goes
    // there; a refused move is the dispatch's to report, and is not retried.
    async fn correct_helper_parent(
        &self,
        session: &ClaudeSessionStream,
        correction: ClaudePendingCorrection,
        call_run: &ClaudeBoundRun,
    ) {
        let ClaudePendingCorrection {
            agent_id,
            child_run_id,
            carrier,
        } = correction;
        if carrier.run_id == call_run.run_id {
            return;
        }
        let delivery = InboundDelivery::ChildRunParentCorrected {
            binding: bound(&ClaudeBoundRun {
                run_id: child_run_id,
                binding_id: carrier.binding_id,
            }),
            child_run_id,
            parent_run_id: call_run.run_id,
        };
        let outcome = self.send(session, delivery, Some("assistant")).await;
        if !matches!(outcome, Some(InboundOutcome::Appended { .. })) {
            return;
        }
        let routes = &self.dependencies.routes;
        if let Some((run_id, route)) = routes.child_route_for(session.session_id, &agent_id)
            && run_id == child_run_id
        {
            routes.bind_child_run(
                run_id,
                ClaudeChildRunRoute {
                    parent_run_id: call_run.run_id,
                    binding_id: call_run.binding_id.clone(),
                    ..route
                },
            );
        }
        session
            .lock()
            .helper_resumes
            .record_parent(&agent_id, child_run_id, call_run.clone());
    }
}

// The ids of the `SendMessage` calls `message` starts. Never held across an await: an async
// body's state holding its closures fails the session task's `Send` proof.
fn message_call_ids(message: &ClaudeMessageFrame) -> impl Iterator<Item = &str> {
    message
        .tool_uses()
        .filter(|(_, tool_name, _)| *tool_name == CLAUDE_MESSAGE_TOOL_NAME)
        .map(|(call_id, ..)| call_id)
}

// Whether `run_id` can still carry a helper's start: a lead run while it is bound and its turn did
// not end interrupted (`continuable_run`), or a helper's child run while its helper runs and the
// daemon did not refuse it. The engine writes no start beneath a run that has ended, and an
// interrupted lead's continue would absorb the helper's.
fn can_carry(routes: &ClaudeRunRoutes, continuable_run: Option<RunId>, run_id: RunId) -> bool {
    if continuable_run == Some(run_id) {
        return false;
    }
    match routes.route_of(run_id) {
        Some(ClaudeRunRoute::Lead { .. }) => true,
        Some(ClaudeRunRoute::Child(route)) => !route.is_refused,
        Some(ClaudeRunRoute::Apart) | None => false,
    }
}

#[cfg(test)]
mod tests;
