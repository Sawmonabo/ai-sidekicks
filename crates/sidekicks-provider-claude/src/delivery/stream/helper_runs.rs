//! A helper's child run: started when routing reads the helper's start, beneath the run of the
//! helper that launched it unless the daemon refused that run, else the lead run, bound by the
//! agent id its frames and requests carry once the run engine answers, and moved on the helper's
//! own notification, confirmed background removal or replacement start. A
//! helper started again in the same process goes beneath the run that read the `SendMessage` call
//! its start names, else, for a start naming its newest own run's call, beneath that run's parent;
//! a start naming a call not read yet is parked until the call is read, or the helper's next frame
//! or end delivers it beneath the run a first start would take. The same helper keeps its node,
//! and an own run that ended interrupted beneath that same run continues. A helper whose run the
//! daemon refused is bound to that ended run all the same, which absorbs its frames, and is
//! stopped. A helper's new own run clears a stop that is not final. A helper's start and end are
//! also rows on the run its start went beneath, and so is its move to the background, from its
//! `task_updated` or a start that runs there from the first. The start is dispatched on the
//! session's task before any later arrival, so a request of the helper finds its run bound. A new
//! child run names the ask, model and effort its `Agent` call asked for, read from the call's
//! pre-tool hook, which Claude Code answers before it runs the call.

use std::sync::Arc;

use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::{RunSettingSource, RunSettingSources};
use sidekicks_contracts::run::subagent::{SubagentId, SubagentLifecyclePayload};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::run_control::HelperStopReason;
use sidekicks_provider::run::delivery::{
    ChildRunSubagent, DeliveryBinding, DeliveryOperation, InboundDelivery, InboundOutcome,
    LateAppendableRow, RunSetupRefusal,
};
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_provider::thread_frame_router::{
    SubagentLifecycleEmission, SubagentLifecycleEventType,
};
use sidekicks_std::mutex_lock::lock;

use super::resumes::{ClaudeHelperResume, ClaudeHelperStart, ClaudeParkedStart};
use super::{
    ClaudeDeliveryStream, ClaudeSessionStream, UNHELD_FRAME_REASON, bound, record_unmapped,
};
use crate::DESCRIPTOR;
use crate::delivery::commands::{CLAUDE_HELPER_TASK_TYPE, ClaudeTaskFrame};
use crate::delivery::system::{ClaudeHelperEnd, read_claude_helper_end};
use crate::event_normalizer::{ClaudeSubagentLifecycleSignal, ClaudeSubagentSignal};
use crate::frame_routing::ClaudeConfirmedEnd;
use crate::hooks::callbacks::helper_calls::ClaudeHelperOpening;
use crate::run::routes::{ClaudeBoundRun, ClaudeChildRunRoute};

impl ClaudeConfirmedEnd {
    fn matches_route(&self, route: &ClaudeChildRunRoute) -> bool {
        Arc::ptr_eq(&self.backgrounded, &route.backgrounded)
    }
}

impl ClaudeDeliveryStream {
    // A helper's start gets a child run beneath the run of the helper that launched it, else the
    // lead run holding the turn as the frame was read, and both its rows go on that run, naming the
    // helper's child run. A resume goes beneath the run that read its `SendMessage` call, else,
    // when it names the call of the helper's newest own start, beneath that start's parent while
    // it runs; a resume naming a call not read yet is parked, and a start or end of the helper
    // first delivers the one parked. `signal` is the lifecycle signal the frame itself carries.
    pub(super) async fn deliver_helper_lifecycle(
        &self,
        session: &ClaudeSessionStream,
        lead_at_read: Option<ClaudeBoundRun>,
        signal: Option<&ClaudeSubagentLifecycleSignal>,
        confirmed: Option<&ClaudeConfirmedEnd>,
        emission: SubagentLifecycleEmission,
    ) {
        // A helper id the transcript cannot hold names no helper a row or a node could show.
        let Ok(subagent_id) = SubagentId::new(emission.subagent_id.clone()) else {
            return;
        };
        self.flush_parked_start(session, &emission.subagent_id)
            .await;
        let routes = &self.dependencies.routes;
        let turn_lead = lead_at_read.or_else(|| routes.lead_run_on(session.session_id));
        let prior = routes.child_route_for(session.session_id, &emission.subagent_id);
        if let Some(end) = confirmed
            && prior
                .as_ref()
                .is_none_or(|(_, route)| !end.matches_route(route))
        {
            return;
        }
        // When the foreground result already emitted the end row, only the start arrives.
        // Either way, retire the previous invocation before a resume can reuse its run id.
        if let Some(start) =
            signal.filter(|signal| signal.signal == ClaudeSubagentSignal::SubagentStart)
            && let Some((run_id, route)) = &prior
        {
            self.finish_helper(
                session,
                *run_id,
                route,
                ClaudeHelperEnd::Replaced(start.prior_outcome),
            )
            .await;
        }
        match emission.event_type {
            SubagentLifecycleEventType::Started => {
                let resume = {
                    let mut readings = session.lock();
                    let continuable_run = readings.continuable_run.map(|(run_id, _)| run_id);
                    readings.helper_resumes.resume_of(
                        routes,
                        continuable_run,
                        &emission.subagent_id,
                        emission.parent_tool_call_id.as_deref(),
                    )
                };
                // It waits for its call, sending nothing yet.
                if resume
                    .as_ref()
                    .is_some_and(|resume| resume.is_awaiting_call)
                {
                    session.lock().helper_resumes.park(ClaudeParkedStart {
                        subagent_id,
                        emission,
                        signal: signal.cloned(),
                        lead_at_read: turn_lead,
                    });
                    return;
                }
                self.start_helper(
                    session,
                    turn_lead.as_ref(),
                    resume.as_ref(),
                    signal,
                    &emission,
                    subagent_id,
                )
                .await;
            }
            SubagentLifecycleEventType::Completed => {
                session.forget_helper_calls_of(&emission.subagent_id);
                session
                    .lock()
                    .helper_tool_calls
                    .end_helper(&emission.subagent_id);
                // An end goes on the run its start went beneath.
                let carrier = prior
                    .as_ref()
                    .map(|(_, route)| ClaudeBoundRun {
                        run_id: route.parent_run_id,
                        binding_id: route.binding_id.clone(),
                    })
                    .or_else(|| turn_lead.clone());
                let Some(carrier) = self
                    .open_carrier(session, carrier, turn_lead.as_ref(), emission.event_type)
                    .await
                else {
                    return;
                };
                // A helper's end names the child run its start was given.
                let child_run_id = prior.as_ref().map(|(run_id, _)| *run_id);
                let payload = subagent_payload(
                    session,
                    &carrier,
                    subagent_id,
                    child_run_id,
                    start_call_of(&emission),
                );
                self.send_lifecycle_row(session, &carrier, emission.event_type, payload)
                    .await;
            }
        }
    }

    // Delivers a helper's start beneath the run its resume names, else its launcher's bound run,
    // else `turn_lead`. Continue an interrupted run beneath that carrier or ask for a new
    // child run when none can continue. A refusal stops this invocation. Answers the child
    // run given and the run it went beneath.
    pub(super) async fn start_helper(
        &self,
        session: &ClaudeSessionStream,
        turn_lead: Option<&ClaudeBoundRun>,
        resume: Option<&ClaudeHelperResume>,
        signal: Option<&ClaudeSubagentLifecycleSignal>,
        emission: &SubagentLifecycleEmission,
        subagent_id: SubagentId,
    ) -> Option<(RunId, ClaudeBoundRun)> {
        let parent_task_id = signal.and_then(|signal| signal.parent_task_id.as_deref());
        // A launcher whose route retired, was never seen or holds a run the daemon refused falls
        // to the lead.
        let launcher = parent_task_id.and_then(|parent| self.helper_run(session, parent));
        let launcher_known = parent_task_id.is_none() || launcher.is_some();
        let carrier = resume
            .and_then(|resume| resume.carrier.clone())
            .or(launcher)
            .or_else(|| turn_lead.cloned());
        let carrier = self
            .open_carrier(session, carrier, turn_lead, emission.event_type)
            .await?;
        let routes = &self.dependencies.routes;
        let parent_tool_call_id = emission.parent_tool_call_id.as_deref();
        let interrupted_run =
            resume.and_then(|resume| resume.interrupted_run_beneath(carrier.run_id));
        let start = match interrupted_run {
            Some(run_id) => self.continue_helper_run(session, &carrier, run_id).await,
            None => ClaudeHelperStart::New,
        };
        let mut model = resume.and_then(|resume| resume.model.clone());
        let role = signal
            .and_then(|signal| signal.subagent_type.clone())
            .or_else(|| resume.and_then(|resume| resume.role.clone()));
        let defaults = role
            .as_ref()
            .and_then(|name| session.helper_defaults.get(name));
        // A dispatch failure leaves this invocation running in Claude Code without a
        // bound child. Deny tools until a later start is admitted.
        let unconfirmed = || {
            (
                None,
                Some(RunSetupRefusal {
                    cause: "the daemon could not confirm this helper's run".to_owned(),
                    is_posture_rejection: false,
                }),
            )
        };
        let mut is_launch = false;
        let (run_id, refusal) = match start {
            ClaudeHelperStart::BeforeCut => return None,
            ClaudeHelperStart::Running(run_id) => (Some(run_id), None),
            ClaudeHelperStart::Refused => unconfirmed(),
            ClaudeHelperStart::New => {
                let helper_call = parent_tool_call_id
                    .and_then(|call_id| session.lock().helper_calls.remove(call_id));
                let (ask, model_id, effort, _opening) = match helper_call {
                    Some(ClaudeHelperOpening { call, opening }) => {
                        // A resume can name its SendMessage or even the original launch.
                        is_launch = resume.is_none()
                            && launcher_known
                            && call.caller_agent_id.as_deref() == parent_task_id;
                        (call.ask, call.model_id, call.effort, opening)
                    }
                    None => (None, None, None, None),
                };
                if model_id.is_some() {
                    model.clone_from(&model_id);
                }
                let child = InboundDelivery::ChildRun {
                    direct: None,
                    binding: DeliveryBinding {
                        binding_id: carrier.binding_id.clone(),
                        operation: parent_tool_call_id.map(|correlation_key| DeliveryOperation {
                            correlation_key,
                            is_opening: false,
                        }),
                    },
                    parent_run_id: carrier.run_id,
                    subagent: ChildRunSubagent {
                        subagent_id: subagent_id.clone(),
                        // Kept as Claude Code gave it, even for a launcher no route knows.
                        parent_subagent_id: parent_task_id
                            .and_then(|parent| SubagentId::new(parent.to_owned()).ok()),
                        name: None,
                        // A role the contract cannot hold reads as absent.
                        role: signal
                            .and_then(|signal| signal.subagent_type.as_deref())
                            .and_then(|role| FreeFormText::new(role.to_owned()).ok()),
                        provider_path: None,
                        ask: ask.or_else(|| signal.and_then(|start| start.prompt.clone())),
                        setting_sources: RunSettingSources {
                            model: model_id.as_ref().map(|_| RunSettingSource::Requested),
                            effort: effort.as_ref().map(|_| RunSettingSource::Requested),
                        },
                        model_id,
                        effort,
                        start_call_id: start_call_of(emission),
                    }
                    .with_saved_defaults(
                        defaults.and_then(|agent| agent.model.as_ref()),
                        defaults.and_then(|agent| agent.effort.as_ref()),
                    ),
                };
                match self.send(session, child, Some("system/task_started")).await {
                    Some(InboundOutcome::ChildRunStarted { run_id, .. }) => (Some(run_id), None),
                    Some(InboundOutcome::ChildRunRefused { run_id, reason }) => {
                        (Some(run_id), Some(reason))
                    }
                    Some(
                        InboundOutcome::TurnOpened
                        | InboundOutcome::Transitioned { .. }
                        | InboundOutcome::Published
                        | InboundOutcome::AskAdmitted
                        | InboundOutcome::Appended { .. }
                        | InboundOutcome::AppendedStamped { .. }
                        | InboundOutcome::Absorbed { .. }
                        | InboundOutcome::NotSentByPerson,
                    ) => (None, None),
                    None => unconfirmed(),
                }
            }
        };
        if let Some(run_id) = run_id {
            let turn_cap = defaults.and_then(|agent| agent.cap);
            let turn_number = sidekicks_provider::port::run_host::AgentRounds::open_helper(
                self.dependencies.engine.as_ref(),
                run_id,
                turn_cap.filter(|_| refusal.is_none()),
            )
            .await;
            let route = ClaudeChildRunRoute {
                role,
                turn_cap,
                turn_number,
                session_id: session.session_id,
                agent_id: subagent_id.clone(),
                parent_run_id: carrier.run_id,
                binding_id: carrier.binding_id.clone(),
                is_refused: refusal.is_some(),
                is_effort_reported: false,
                backgrounded: signal
                    .and_then(|start| start.backgrounded.clone())
                    .unwrap_or_default(),
            };
            {
                let mut state = session.lock();
                state.request_reports.clear_context(run_id);
                state
                    .helper_resumes
                    .record_start(parent_tool_call_id, run_id, &route, model);
            }
            routes.bind_child_run(run_id, route);
            // Its new own run clears a stop that is not final; refused again, it is stopped
            // again below.
            lock(&self.dependencies.pauses)
                .release_helper(session.session_id, &emission.subagent_id);
        }
        let is_refused = refusal.is_some();
        // A refused helper still runs in Claude Code: its next tool use is denied, so it reports
        // and finishes while the lead's turn goes on.
        if let Some(refusal) = refusal {
            lock(&self.dependencies.pauses).stop_helper(
                session.session_id,
                &emission.subagent_id,
                HelperStopReason::SetupRefused { refusal },
            );
        }
        let child_run_id =
            run_id.or_else(|| routes.child_run_for(session.session_id, &emission.subagent_id));
        let mut payload = subagent_payload(
            session,
            &carrier,
            subagent_id,
            child_run_id,
            start_call_of(emission),
        );
        payload.task = signal.and_then(|start| start.task.clone());
        payload.is_launch = is_launch && run_id.is_some() && payload.parent_tool_call_id.is_some();
        self.send_lifecycle_row(session, &carrier, emission.event_type, payload)
            .await;
        // A helper started in the background is there from its start.
        if run_id.is_some()
            && !is_refused
            && signal.and_then(|signal| signal.is_backgrounded) == Some(true)
        {
            self.send_backgrounded_row(session, &emission.subagent_id)
                .await;
        }
        run_id.map(|run_id| (run_id, carrier))
    }

    // A helper Claude Code moved to the background by its `task_updated` gets its
    // `agent.subagent.backgrounded` row, naming its child run, on the run its start went beneath,
    // a start of it still parked delivered first; a task no unrefused helper route names, a
    // command's, gets none.
    pub(super) async fn move_helper_to_background(
        &self,
        session: &ClaudeSessionStream,
        helper_id: &str,
    ) {
        self.flush_parked_start(session, helper_id).await;
        self.send_backgrounded_row(session, helper_id).await;
    }

    // The first background report for this invocation also confirms any outstanding move.
    async fn send_backgrounded_row(&self, session: &ClaudeSessionStream, helper_id: &str) {
        let Some((child_run_id, route)) = self
            .dependencies
            .routes
            .child_route_for(session.session_id, helper_id)
            .filter(|(_, route)| !route.is_refused)
        else {
            return;
        };
        if route.backgrounded.set(()).is_err() {
            return;
        }
        let carrier = ClaudeBoundRun {
            run_id: route.parent_run_id,
            binding_id: route.binding_id,
        };
        let payload = subagent_payload(session, &carrier, route.agent_id, Some(child_run_id), None);
        self.send_row(
            session,
            &carrier,
            LateAppendableRow::AgentSubagentBackgrounded(payload),
            "system/task_updated",
        )
        .await;
    }

    // A helper's child run moves on its own `task_notification`, read with why the daemon stopped
    // the helper, then its route retires. The end is the daemon's own where the person stopped the
    // helper from the console or a pause or an interrupt holds it, so an end landing on a run
    // already interrupted is no late event. A start of the helper still parked is delivered first.
    pub(super) async fn end_helper(&self, session: &ClaudeSessionStream, task: &ClaudeTaskFrame) {
        if task
            .task_type()
            .is_some_and(|kind| kind != CLAUDE_HELPER_TASK_TYPE)
        {
            return;
        }
        let Some(task_id) = task.task_id() else {
            return;
        };
        self.flush_parked_start(session, task_id).await;
        let routes = &self.dependencies.routes;
        let Some((child_run_id, route)) = routes.child_route_for(session.session_id, task_id)
        else {
            return;
        };
        self.finish_helper(
            session,
            child_run_id,
            &route,
            ClaudeHelperEnd::Notification(task),
        )
        .await;
    }

    pub(super) async fn finish_confirmed_helper(
        &self,
        session: &ClaudeSessionStream,
        helper: &str,
        end: &ClaudeConfirmedEnd,
    ) {
        if let Some((run_id, route)) = self
            .dependencies
            .routes
            .child_route_for(session.session_id, helper)
            && end.matches_route(&route)
        {
            self.finish_helper(session, run_id, &route, ClaudeHelperEnd::Confirmed(end))
                .await;
        }
    }

    // Stops and holds are recorded under the same lock. Drop the old route there too, before
    // waiting on the engine, so an in-flight control cannot transfer a hold to a replacement.
    async fn finish_helper(
        &self,
        session: &ClaudeSessionStream,
        child_run_id: RunId,
        route: &ClaudeChildRunRoute,
        end: ClaudeHelperEnd<'_>,
    ) {
        let agent_id = route.agent_id.as_str();
        let (change, is_daemon_interrupt_end) = {
            let mut pauses = lock(&self.dependencies.pauses);
            let stop = pauses.helper_stop_reason(&session.session_id, agent_id);
            let Some(change) = read_claude_helper_end(end, child_run_id, stop.as_ref()) else {
                return;
            };
            if !self
                .dependencies
                .routes
                .retire_child_run(child_run_id, route)
            {
                return;
            }
            let is_held = pauses.is_helper_held(&session.session_id, agent_id);
            // An ended helper holds no callback, so none is answered.
            pauses.resume_helper(&session.session_id, agent_id, None);
            (
                change,
                matches!(stop, Some(HelperStopReason::StopAll)) || is_held,
            )
        };
        drop(lock(&self.dependencies.helper_steers).take(session.session_id, agent_id));
        // A refused run ended failed at its setup, whatever Claude Code reports of the helper.
        let is_interrupted = !route.is_refused
            && (matches!(change.entry, RunStateEntry::Interrupted { .. })
                || (matches!(change.entry, RunStateEntry::Completed { .. })
                    && self.dependencies.engine.has_reached_turn_cap(child_run_id)));
        let completed =
            !is_daemon_interrupt_end && matches!(change.entry, RunStateEntry::Completed { .. });
        let delivery = InboundDelivery::RunLifecycle {
            binding: bound(&ClaudeBoundRun {
                run_id: child_run_id,
                binding_id: route.binding_id.clone(),
            }),
            turn_end: sidekicks_provider::run::turn_end::ProviderTurnEnd::for_helper(
                route.turn_number,
                &change.entry,
            ),
            change,
            is_daemon_interrupt_end,
        };
        session.lock().helper_resumes.record_end(
            agent_id,
            child_run_id,
            is_interrupted,
            completed,
            end,
        );
        let kind = match end {
            ClaudeHelperEnd::Notification(_) => "system/task_notification",
            ClaudeHelperEnd::Confirmed(end) => end.frame_kind,
            ClaudeHelperEnd::Replaced(_) => "system/task_started",
        };
        self.send(session, delivery, Some(kind)).await;
    }

    // The child run of the helper `agent_id` with its binding, while it is bound and the daemon did
    // not refuse it.
    pub(super) fn helper_run(
        &self,
        session: &ClaudeSessionStream,
        agent_id: &str,
    ) -> Option<ClaudeBoundRun> {
        self.dependencies
            .routes
            .child_route_for(session.session_id, agent_id)
            .filter(|(_, route)| !route.is_refused)
            .map(|(run_id, route)| ClaudeBoundRun {
                run_id,
                binding_id: route.binding_id,
            })
    }

    // The run a helper's start or end of `event_type` goes on, with the lead's turn opened first:
    // a helper's start can be its turn's first frame, which opens the turn before its rows, and a
    // background helper's start or end after its turn ended opens none. With no run, the frame is
    // recorded as held by none.
    async fn open_carrier(
        &self,
        session: &ClaudeSessionStream,
        carrier: Option<ClaudeBoundRun>,
        turn_lead: Option<&ClaudeBoundRun>,
        event_type: SubagentLifecycleEventType,
    ) -> Option<ClaudeBoundRun> {
        let Some(carrier) = carrier else {
            record_unmapped(
                session,
                &session.unheld_reports,
                lifecycle_wire_type(event_type),
                UNHELD_FRAME_REASON,
            );
            return None;
        };
        if let Some(turn_lead) = turn_lead {
            self.open_turn(session, turn_lead, false).await;
        }
        Some(carrier)
    }

    // The helper's start or end row on `carrier`, naming its child run.
    async fn send_lifecycle_row(
        &self,
        session: &ClaudeSessionStream,
        carrier: &ClaudeBoundRun,
        event_type: SubagentLifecycleEventType,
        payload: SubagentLifecyclePayload,
    ) {
        let row = match event_type {
            SubagentLifecycleEventType::Started => LateAppendableRow::AgentSubagentStarted(payload),
            SubagentLifecycleEventType::Completed => {
                LateAppendableRow::AgentSubagentCompleted(payload)
            }
        };
        self.send_row(session, carrier, row, lifecycle_wire_type(event_type))
            .await;
    }
}

impl ClaudeSessionStream {
    /// Keeps what the helper call `helper_call` asked for until its helper's start takes it, or
    /// its caller's turn ends with no start: the lead's at its turn-ending `result`, a helper's at
    /// its own end.
    pub(crate) fn record_helper_call(&self, helper_call: ClaudeHelperOpening) {
        self.lock()
            .helper_calls
            .insert(helper_call.call.call_id.clone(), helper_call);
    }

    /// Forgets a helper call that failed before starting a helper.
    pub(crate) fn forget_helper_call(&self, call_id: &str) {
        self.lock().helper_calls.remove(call_id);
    }

    /// Forgets the helper call whose pre-tool hook the request `request_id` carried, once Claude
    /// Code withdraws it or a held call is released with a deny: neither starts a helper.
    pub(crate) fn forget_helper_call_of_request(&self, request_id: &str) {
        self.lock()
            .helper_calls
            .retain(|_, helper_call| helper_call.call.request_id != request_id);
    }

    /// Forgets every helper call of the lead's that no start took by its turn's end: Claude Code
    /// starts a call's helper before the call answers, so the call was denied or interrupted.
    pub(crate) fn forget_lead_helper_calls(&self) {
        self.lock()
            .helper_calls
            .retain(|_, helper_call| helper_call.call.caller_agent_id.is_some());
    }

    // Forgets every helper call of the helper `agent_id` that no start took by its end, as the
    // lead's are at its turn's end.
    fn forget_helper_calls_of(&self, agent_id: &str) {
        self.lock()
            .helper_calls
            .retain(|_, helper_call| helper_call.call.caller_agent_id.as_deref() != Some(agent_id));
    }
}

// The row of the helper `subagent_id` on `carrier`, naming its child run and the call it was opened
// under where known.
fn subagent_payload(
    session: &ClaudeSessionStream,
    carrier: &ClaudeBoundRun,
    subagent_id: SubagentId,
    child_run_id: Option<RunId>,
    parent_tool_call_id: Option<ToolCallId>,
) -> SubagentLifecyclePayload {
    SubagentLifecyclePayload {
        session_id: session.session_id,
        run_id: carrier.run_id,
        provider: DESCRIPTOR.provider_id(),
        subagent_id,
        child_run_id,
        parent_tool_call_id,
        task: None,
        is_launch: false,
        source_epoch: None,
        source_position: None,
    }
}

// The call a helper's start or end names, where the contract can hold it.
fn start_call_of(emission: &SubagentLifecycleEmission) -> Option<ToolCallId> {
    emission
        .parent_tool_call_id
        .as_deref()
        .and_then(|call| ToolCallId::new(call.to_owned()).ok())
}

fn lifecycle_wire_type(event_type: SubagentLifecycleEventType) -> &'static str {
    match event_type {
        SubagentLifecycleEventType::Started => "system/task_started",
        SubagentLifecycleEventType::Completed => "system/task_notification",
    }
}

#[cfg(test)]
pub(super) mod tests;
