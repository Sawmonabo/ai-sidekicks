//! Background tasks can outlive their opening turn. Keep commands, tool rows and metered
//! usage on the lead or helper run that started them. A task notification closes its
//! command window or supplies the result and trace of its held tool call.

use std::sync::Arc;

use jiff::Timestamp;
use serde_json::value::RawValue;
use sidekicks_contracts::event::envelope::EventOccurredAt;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::subagent::{SubagentId, SubagentProgressPayload};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::tool_call_status::{TOOL_CALL_STATUS_MAX_LEN, ToolCallStatusKey};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::delivery_dispatch::dispatch_delivery;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::reorder_buffer::{ReorderBufferedEvent, ReorderPairingRole};
use sidekicks_provider::port::held_tool_calls::HeldToolCall;
use sidekicks_provider::port::tool_traces::is_recording_tool_traces;
use sidekicks_provider::port::usage_sink::{MeteredUsage, MeteredUsageOwner};
use sidekicks_provider::run::delivery::LateAppendableRow;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::text_cut::cut_to_code_points;

use super::{ClaudeDeliveryStream, ClaudeSessionStream, report_engine_failure};
use crate::DESCRIPTOR;
use crate::delivery::claude_delivery_origin;
use crate::delivery::commands::{
    CLAUDE_TOOL_SERVER_TASK_TYPE, ClaudeCommandFact, ClaudeTaskFrame, ClaudeTaskOwner,
};
use crate::delivery::mcp_tasks::ClaudeHeldCallEnd;
use crate::delivery::messages::{
    ClaudeKeptTrace, ClaudeOpenToolCall, close_opened_call, record_claude_traces,
};
use crate::delivery::run_readings::{ClaudeRow, ClaudeRowDelivery};
use crate::delivery::tool_call_action::ClaudeToolHeading;
use crate::event_normalizer::ClaudeWireFrameKind;
use crate::frame_routing::ClaudeMeteredReading;
use crate::pricing::{price_claude_rows, record_for_price};
use crate::run::routes::ClaudeBoundRun;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::transport::declarations::{ClaudeHelperCounts, ClaudeModelCost};

mod cut_settle;
mod exit_settle;
mod rest_settle;
mod resume;

pub(super) use self::exit_settle::ClaudeExitHolds;

/// Why usage Claude Code reported is not recorded: no run holds the session's thread, no helper's
/// route names a binding and the session runs on no binding now.
#[derive(Debug, thiserror::Error)]
#[error("Claude Code reported usage while no run of the session could carry it")]
struct ClaudeUsageUnheld;

// The native task id remains stable through a resumed or late close, even if the
// provider has already opened a new call using the same tool id.
fn status_key(run_id: RunId, tool_use_id: &str, task_id: &str) -> Option<ToolCallStatusKey> {
    Some(ToolCallStatusKey {
        run_id,
        tool_call_id: ToolCallId::new(tool_use_id.to_owned()).ok()?,
        task_id: FreeFormText::new(task_id.to_owned()).ok()?,
        opening_server: None,
        opening_tool_name: None,
    })
}

impl ClaudeDeliveryStream {
    /// Append a display snapshot under its launcher's run. Task totals never enter metering.
    pub(super) async fn helper_progress(
        &self,
        session: &ClaudeSessionStream,
        helper: String,
        counts: ClaudeHelperCounts,
        wire: &str,
    ) {
        self.flush_parked_start(session, &helper).await;
        let Some((child_run_id, carrier)) = session.lock().helper_resumes.progress_target(&helper)
        else {
            return;
        };
        let Ok(subagent_id) = SubagentId::new(helper) else {
            return;
        };
        let payload = SubagentProgressPayload {
            session_id: session.session_id,
            run_id: carrier.run_id,
            child_run_id,
            subagent_id,
            provider: DESCRIPTOR.provider_id(),
            tokens: counts.tokens,
            tool_count: counts.tools,
            source_epoch: None,
            source_position: None,
        };
        self.send_row(
            session,
            &carrier,
            LateAppendableRow::AgentSubagentProgress(payload),
            wire,
        )
        .await;
    }

    /// Takes one task frame of `kind`, `frame_kind` on the wire, read once off `text`: a helper's
    /// end moves its child run, the frame's command or tool-server task is read on the run that
    /// started it, the helper's child run where a helper started it and `lead` otherwise, a held
    /// call's end closes it, traced with its notification while `Record traces` is on, and its
    /// progress becomes its status line, a call a resume rebuilt is kept by its restored start or
    /// ended by the first list that leaves it out. Only helpers without a bound run hold
    /// traces outside the ordinary task lifecycle.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "only the task frames reach this read, and a move changes no held call"
    )]
    pub(super) async fn take_task_frame(
        &self,
        session: &ClaudeSessionStream,
        kind: &ClaudeWireFrameKind,
        frame_kind: &str,
        text: &str,
        lead: Option<ClaudeBoundRun>,
        process: sidekicks_provider::process_identity::ProviderProcessIdentity,
    ) {
        let Some(task) = ClaudeTaskFrame::read(text) else {
            return;
        };
        let account = session
            .account()
            .admission()
            .map(|(_, admission)| admission);
        let lead = lead.or_else(|| self.dependencies.routes.lead_run_on(session.session_id));
        let is_tracing = is_recording_tool_traces(&self.dependencies.tool_traces);
        let (fact, ends, trace) = {
            let mut guard = session.lock();
            let readings = &mut *guard;
            let fact =
                readings
                    .command_tasks
                    .read_frame(kind, &task, session.session_id, |parent| {
                        let account = account.clone().unwrap_or_default();
                        let Some(parent) = parent else {
                            return Some((lead.clone()?, ClaudeTaskOwner::Lead(account)));
                        };
                        let (run_id, route) = session.bound_helper(parent)?;
                        Some((
                            ClaudeBoundRun {
                                run_id,
                                binding_id: route.binding_id,
                            },
                            ClaudeTaskOwner::Helper(account, Arc::downgrade(&route.backgrounded)),
                        ))
                    });

            // A validated background notification may start a turn after the list
            // empties. Keep only its original independent run open until then.
            if session.is_independent_agent
                && readings.turn.is_none()
                && let Some(run) = fact.as_ref().and_then(ClaudeCommandFact::waking_run)
                && readings.carried_ends.contains_key(&run)
            {
                readings.pending_command_notification = Some(run);
            }
            let held = &mut readings.tool_server_tasks;
            let (ends, progress, trace) = match kind {
                ClaudeWireFrameKind::SystemTaskStarted => {
                    held.check_stop_target(&task);
                    let helpers = &mut readings.helper_tool_calls;
                    if !helpers.observe_task_run(&task)
                        && task
                            .task_type()
                            .is_none_or(|kind| kind == CLAUDE_TOOL_SERVER_TASK_TYPE)
                        && let Some(task_id) = task.task_id()
                    {
                        // A restored or retried task keeps its original opener. A new task
                        // without a parent can claim only one matching call across threads.
                        if held.knows_task(task_id) {
                            if held.observe_start(&task, &mut readings.open_tool_calls, None) {
                                readings.restored_calls.confirm(task_id);
                            }
                        } else if let Some(id) = task.tool_use_id()
                            && task.parent_task_id().is_none()
                            && readings
                                .open_tool_calls
                                .get(id)
                                .is_some_and(ClaudeOpenToolCall::is_mcp)
                        {
                            if !helpers.has_mcp_opening(id) {
                                held.observe_start(&task, &mut readings.open_tool_calls, None);
                            }
                        } else {
                            helpers.observe_start(&task, held);
                        }
                    }
                    (Vec::new(), None, None)
                }
                ClaudeWireFrameKind::SystemTaskNotification => {
                    // Capture the original result even if an undo must defer the close.
                    let mut trace = None;
                    let end = held.release(&task, |call| {
                        if is_tracing && let Some(result) = read_traced_ending(session, text) {
                            trace = call.opened.take_trace(
                                session.session_id,
                                &call.tool_use_id,
                                || result,
                            );
                        }
                    });
                    if let Some(call) = readings.helper_tool_calls.release(&task)
                        && is_tracing
                        && let Some(result) = read_traced_ending(session, text)
                    {
                        trace = Some(call.into_trace(session.session_id, result));
                    }
                    (end.into_iter().collect(), None, trace)
                }
                ClaudeWireFrameKind::SystemBackgroundTasksChanged => {
                    let ends = held.settle_unlisted(&task, &mut readings.restored_calls);
                    readings.helper_tool_calls.drop_unlisted(&task);
                    (ends, None, None)
                }
                ClaudeWireFrameKind::SystemTaskProgress
                | ClaudeWireFrameKind::SystemTaskUpdated => {
                    readings.helper_tool_calls.observe_task_run(&task);
                    let progress = held
                        .observe_update(&task, &mut readings.restored_calls)
                        .filter(|_| *kind == ClaudeWireFrameKind::SystemTaskProgress);
                    (Vec::new(), progress, None)
                }
                _ => (Vec::new(), None, None),
            };
            // Undo takes a held task under this same lock. Publish before it can
            // clear the line, without waiting on delivery or trace storage.
            if let (Some((run_id, tool_use_id, summary)), Some(statuses)) =
                (progress, self.dependencies.tool_call_statuses.port())
            {
                if let (Some(call), Ok(status)) = (
                    task.task_id()
                        .and_then(|id| status_key(run_id, &tool_use_id, id)),
                    FreeFormText::<TOOL_CALL_STATUS_MAX_LEN>::new(
                        cut_to_code_points(&summary, TOOL_CALL_STATUS_MAX_LEN).to_owned(),
                    ),
                ) {
                    statuses.publish_tool_call_status(session.session_id, call, status);
                } else {
                    tracing::warn!(
                        session_id = %session.session_id,
                        tool_use_id = %tool_use_id,
                        "a Claude Code background call's id or progress line is not one a status \
                         line can carry, so the line is not published"
                    );
                }
            }
            (fact, ends, trace)
        };
        if let Some(fact) = &fact {
            fact.close_windows(&self.dependencies.command_windows, Some(process));
        }
        if *kind == ClaudeWireFrameKind::SystemTaskNotification {
            self.end_helper(session, &task).await;
        }
        self.close_held_calls(session, ends, frame_kind).await;
        record_claude_traces(&self.dependencies.tool_traces, trace).await;
        if let (Some(fact), Some(sets)) = (fact, self.dependencies.command_output.port()) {
            fact.publish(&**sets);
        }
    }

    /// Records each metered reading on the run whose thread spent it: the session's own on
    /// `lead`'s binding, a helper's as the helper's, which the record counts toward the helper's
    /// own run, on its child route's binding, else the lead's. A reading no route names goes on the
    /// binding the session runs on now; one no binding can carry is recorded as a diagnostic. Each
    /// row recorded on a model is kept for its price.
    pub(super) async fn record_metered(
        &self,
        session: &ClaudeSessionStream,
        lead: Option<&ClaudeBoundRun>,
        metered: Vec<ClaudeMeteredReading>,
    ) {
        let routes = &self.dependencies.routes;
        let lead_binding = || {
            lead.cloned()
                .or_else(|| routes.lead_run_on(session.session_id))
                .map(|lead| lead.binding_id)
                .or_else(|| {
                    self.dependencies
                        .command_output
                        .port()
                        .and_then(|sets| sets.binding_now(&session.session_id))
                })
        };
        for reading in metered {
            let (binding_id, owner) = match reading.subagent_id {
                Some(agent_id) => {
                    let child_binding = routes
                        .child_route_for(session.session_id, &agent_id)
                        .map(|(_, route)| route.binding_id);
                    let owner = SubagentId::new(agent_id)
                        .map_or(MeteredUsageOwner::Run, MeteredUsageOwner::Helper);
                    (child_binding.or_else(lead_binding), owner)
                }
                None => (lead_binding(), MeteredUsageOwner::Run),
            };
            let Some(binding_id) = binding_id else {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    session.session_id,
                    "metered usage",
                    &ClaudeUsageUnheld,
                );
                continue;
            };
            let metered = MeteredUsage {
                session_id: session.session_id,
                binding_id: Some(binding_id),
                owner,
                delta: reading.delta,
                provider_account_id: None,
            };
            self.record_usage(session, metered, reading.is_residual)
                .await;
        }
    }

    /// Streamed rows and late corrections both reduce the model's unassigned result spend.
    pub(super) async fn record_usage(
        &self,
        session: &ClaudeSessionStream,
        mut reading: MeteredUsage,
        is_residual: bool,
    ) {
        let Some(sink) = self.dependencies.usage.port() else {
            return;
        };
        if matches!(
            reading.owner,
            MeteredUsageOwner::Helper(_) | MeteredUsageOwner::HelperRun { .. }
        ) {
            let account = reading
                .provider_account_id
                .clone()
                .unwrap_or_else(|| session.provider_account_id());
            lock(&session.result_pricing).deduct_booked(&account, &mut reading.delta);
            if reading.delta.is_unchanged() {
                return;
            }
        }
        match record_for_price(&**sink, reading).await {
            Ok(Some(kept)) => {
                let mut pricing = lock(&session.result_pricing);
                if is_residual {
                    pricing.note_residual(&kept);
                }
                pricing.keep(kept);
            }
            Ok(None) => {}
            Err(error) => report_engine_failure(session, "metered usage", &*error),
        }
    }

    /// Prices the rows `session`'s process kept at a lead `result` stating `model_costs`, each
    /// model's usage and cost since the process's previous result, whether or not the result ends
    /// a turn. The spend an entry states that no row showed is first recorded on `lead`'s binding,
    /// or where a reading no route names goes, on the lead's `thread_id`, and priced with the rest.
    pub(crate) async fn price_result(
        &self,
        session: &ClaudeSessionStream,
        model_costs: Vec<ClaudeModelCost>,
        lead: Option<ClaudeBoundRun>,
        thread_id: &str,
    ) {
        let unshown = lock(&session.result_pricing).take_unshown_spend(&model_costs, thread_id);
        let readings = unshown
            .into_iter()
            .map(|delta| ClaudeMeteredReading {
                is_residual: true,
                subagent_id: None,
                delta,
            })
            .collect();
        self.record_metered(session, lead.as_ref(), readings).await;
        let account = session.provider_account_id();
        let models = lock(&session.result_pricing).take_at_result(
            &model_costs,
            session.session_id,
            &account,
        );
        price_claude_rows(&self.dependencies.pricing, session.session_id, models).await;
    }

    /// Prices the rows `session`'s process kept with no `result` to price them, from the price
    /// list.
    pub(crate) async fn price_process_end(&self, session: &ClaudeSessionStream) {
        let models = lock(&session.result_pricing).take_all();
        price_claude_rows(&self.dependencies.pricing, session.session_id, models).await;
    }

    /// Closes each held call in `ends`, read off a frame of `wire`, through the reorder buffer.
    /// Each close is appended after its run and unpaired, since its stand-in result already
    /// answered the call's opening. A saved ending supplies the trace when no live
    /// notification already took the arguments.
    pub(super) async fn close_held_calls(
        &self,
        session: &ClaudeSessionStream,
        mut ends: Vec<ClaudeHeldCallEnd>,
        wire: &str,
    ) {
        if ends.is_empty() {
            return;
        }
        let traces: Vec<ClaudeKeptTrace> = ends
            .iter_mut()
            .filter_map(|end| {
                let notification = end.notification.take()?;
                end.opened
                    .take_trace(session.session_id, &end.tool_use_id, || notification)
            })
            .collect();
        let rows = ends
            .into_iter()
            .filter_map(|end| self.held_call_close(session.session_id, end))
            .map(|event| ReorderBufferedEvent {
                tool_call_id: None,
                pairing_role: ReorderPairingRole::Unpaired,
                event,
            })
            .collect();
        self.admit_rows(session, rows, wire).await;
        record_claude_traces(&self.dependencies.tool_traces, traces).await;
    }

    /// Closes each of `session_id`'s held calls in `ends` straight out, past the reorder buffer,
    /// one at a time in `ends`' order, each appended after its run on the binding its opening
    /// names. This is the close for a call no stream frame carries: an undo's cut call, or a held
    /// call of a session no process runs; each close has landed, or its refusal is logged as the
    /// dispatch logs it, when this answers.
    pub(crate) async fn close_held_calls_directly(
        &self,
        session_id: SessionId,
        ends: Vec<ClaudeHeldCallEnd>,
    ) {
        for end in ends {
            let Some(close) = self.held_call_close(session_id, end) else {
                continue;
            };
            // The close pairs with nothing, since the call's stand-in answered its opening, and no
            // account is at hand; a refusal's diagnostic names the binding.
            let delivery = close.row.into_inbound(close.binding_id, None, close.body);
            dispatch_delivery(
                &*self.dependencies.dispatch,
                claude_delivery_origin(None, None),
                delivery,
            )
            .await;
        }
    }

    // The close of `session_id`'s held call `end`, on the run its opening recorded and that run's
    // binding, with its task's body, its status line cleared; none, logged, for a call id no row
    // can carry.
    fn held_call_close(
        &self,
        session_id: SessionId,
        end: ClaudeHeldCallEnd,
    ) -> Option<ClaudeRowDelivery> {
        let ClaudeHeldCallEnd {
            task_id,
            tool_use_id,
            opened,
            outcome,
            text,
            ..
        } = end;
        if let (Some(statuses), Some(call)) = (
            self.dependencies.tool_call_statuses.port(),
            status_key(opened.run().run_id, &tool_use_id, &task_id),
        ) {
            statuses.clear_tool_call_status(session_id, call);
        }
        let binding_id = opened.run().binding_id.clone();
        let Some(row) = close_opened_call(
            opened,
            &tool_use_id,
            Some(task_id),
            session_id,
            outcome,
            Timestamp::now(),
        ) else {
            tracing::warn!(
                %session_id,
                tool_use_id = %tool_use_id,
                "a Claude Code background call or task id exceeds the row limit, so its close is \
                 not recorded"
            );
            return None;
        };
        Some(ClaudeRowDelivery {
            binding_id,
            operation: None,
            row: ClaudeRow::AfterRun(row),
            body: text,
            message_key: None,
        })
    }
}

// A held call's ending as Claude Code wrote it, its task notification or its saved ending, as
// the call's traced result; `None`, logged, for text that is not one JSON value, which leaves the
// call untraced.
fn read_traced_ending(session: &ClaudeSessionStream, text: &str) -> Option<Box<RawValue>> {
    RawValue::from_string(text.to_owned())
        .inspect_err(|error| {
            tracing::warn!(
                session_id = %session.session_id,
                error = error as &(dyn std::error::Error + 'static),
                "a Claude Code background call's ending is not one JSON value, so its call is not \
                 traced"
            );
        })
        .ok()
}

// No invocation time means no duration, even if the session was just resumed.
fn rebuilt_opening(call: &HeldToolCall) -> ClaudeOpenToolCall {
    let mut opened = ClaudeOpenToolCall::new(
        call.tool_name.clone(),
        ClaudeBoundRun {
            run_id: call.run_id,
            binding_id: call.binding_id.clone(),
        },
        call.invoked_at
            .as_ref()
            .and_then(EventOccurredAt::timestamp),
    );
    opened.heading = ClaudeToolHeading::restored(&call.heading);
    opened
}
