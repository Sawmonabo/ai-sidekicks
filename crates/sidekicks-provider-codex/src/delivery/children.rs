//! A helper Codex starts is a child run beneath the run whose tool call spawned it: its start and
//! end are delivered as the child run and as the `subagent.started` / `subagent.completed` rows,
//! which name that tool call where Codex gave one, and its own rows, which arrive on its own
//! thread, are delivered on the child run between the two, in frame order. The helper outlives
//! that run: a later message opens a new own run on it.

use std::time::Duration;

use serde_json::value::RawValue;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_HANDLE_MAX_LEN;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::control::StopTrigger;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::MessageContent;
use sidekicks_contracts::run::queued::{RunSettingSource, RunSettingSources};
use sidekicks_contracts::run::subagent::{SubagentId, SubagentLifecyclePayload};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::run_control::HelperStopReason;
use sidekicks_provider::driver::session_control::RequestedEffort;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::DeliveryOperation;
use sidekicks_provider::run::delivery::LateAppendableRow;
use sidekicks_provider::run::delivery::{
    ChildRunSubagent, DeliveryBinding, DirectHelperInput, InboundDelivery, InboundOutcome,
    RunSettings,
};
use sidekicks_provider::run::state_entry::RunStateEntry;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{ITEM_COMPLETED_METHOD, TURN_COMPLETED_METHOD, TURN_START_METHOD};
use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::memory::{CodexBoundChildRun, CodexChildRun, CodexSpawnCall, HelperAdmission};
use crate::delivery::reviewer::end_codex_review_turn;
use crate::delivery::rows::CodexRowRun;
use crate::mcp::proxy::CodexProxy;
use crate::run::control::failed_codex_run;
use crate::service::supervisor::routing::CodexMultiAgentVersion;
use crate::session::errors::CodexError;
use crate::session::establishment::helpers::bind_codex_helper_run;
use crate::session::helper_roles::DEFAULT_ROLE;
use crate::session::state::CodexSessionRecord;
use crate::thread::view::{CodexThreadReading, request_thread_reading};
use crate::turn_evidence::{CodexTurnStatus, compose_codex_child_terminal};

pub(crate) mod activity;
pub(crate) mod background;
mod direct;
pub(crate) mod later_runs;

/// A snapshot for the next run, never evidence of a model request by itself.
#[derive(Clone, Default)]
pub(crate) struct CodexHelperSettings {
    /// Model to attribute the thread's usage to when no request supplies one.
    pub(crate) model: Option<String>,
    effort: Option<ProviderToken>,
    sources: RunSettingSources,
    /// A safety reroute applies to one native turn only.
    pub(crate) rerouted: Option<(String, String)>,
}

impl CodexHelperSettings {
    /// A thread's own settings, where available. Native null gives no specific level.
    pub(crate) fn configured(model: Option<String>, effort: Option<RequestedEffort>) -> Self {
        let effort = match effort {
            Some(RequestedEffort::Level(level)) => Some(level),
            Some(RequestedEffort::ModelDefault) | None => None,
        };
        Self {
            sources: RunSettingSources {
                model: model.as_ref().map(|_| RunSettingSource::Configured),
                effort: effort.as_ref().map(|_| RunSettingSource::Configured),
            },
            model,
            effort,
            rerouted: None,
        }
    }

    /// Refresh current settings without losing the active turn's temporary route.
    pub(crate) fn refresh(&mut self, mut settings: Self) {
        settings.rerouted = self.rerouted.take();
        *self = settings;
    }

    /// Capture both values from the same native thread.
    pub(crate) fn read(thread: &CodexThreadReading) -> Self {
        Self::configured(thread.model.clone(), thread.reasoning_effort.clone())
    }

    /// A spawn and a subsequent thread read need not agree. Keep the launch on
    /// its own run, and use the latest thread snapshot for later turns.
    pub(crate) fn launched(
        &self,
        model: Option<String>,
        effort: Option<String>,
        version: CodexMultiAgentVersion,
    ) -> Self {
        let mut launch = self.clone();
        let source = match version {
            CodexMultiAgentVersion::V1 => RunSettingSource::Requested,
            CodexMultiAgentVersion::V2 => RunSettingSource::ResolvedAtLaunch,
        };
        if let Some(model) = model {
            if self.model.as_ref() != Some(&model) {
                launch.effort = None;
                launch.sources.effort = None;
            }
            launch.model = Some(model);
            launch.sources.model = Some(source);
        }
        if let Some(effort) = effort.and_then(|value| ProviderToken::new(value).ok()) {
            launch.effort = Some(effort);
            launch.sources.effort = Some(source);
        }
        launch
    }

    /// A model used only for pricing cannot establish a run's launch settings.
    pub(crate) fn into_run_settings(mut self) -> RunSettings {
        let model_id = self
            .model
            .filter(|_| self.sources.model.is_some())
            .and_then(|model| ProviderToken::new(model).ok());
        if model_id.is_none() {
            self.sources.model = None;
        }
        RunSettings {
            model_id,
            effort: self.effort,
            setting_sources: self.sources,
        }
    }
}

/// What a helper's child run carries from Codex: its names and path, the ask it was spawned with,
/// and the model and effort it runs on, each `None` where Codex gives none or one the contract
/// refuses.
pub(crate) struct CodexHelperStart {
    /// Its nickname, `agentNickname` on the `thread/read` of its conversation.
    pub(crate) name: Option<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>>,
    /// The role it was started in, `agentRole` on the same read.
    pub(crate) role: Option<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>>,
    /// Its path in Codex's tree of helpers, `agentPath` on the spawn item; a v1 spawn names none.
    pub(crate) provider_path: Option<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>>,
    /// The ask it was spawned with, `prompt` on a v1 spawn item, whole; on a v2 one, which carries
    /// no ask, the task name its path ends in, in words.
    pub(crate) ask: Option<MessageContent>,
    /// Model and effort observed for this run.
    pub(crate) settings: CodexHelperSettings,
    /// The multi-agent version that spawned it.
    pub(crate) multi_agent_version: CodexMultiAgentVersion,
}

/// What a thread is to the session's helpers.
pub(crate) enum ChildRunLookup {
    /// No helper of the session runs on it.
    NotAHelper,
    /// A helper whose start was absorbed, or a resting one whose next run has not opened, so no
    /// run owns its rows.
    Unstarted,
    /// A helper's child run, which owns its rows: started, or refused and ended, absorbing them.
    Bound {
        /// The child run its rows go on.
        run: CodexRowRun,
        /// The event of its `subagent.started` row, which a flag about its turns points at.
        start_row_event_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    },
}

impl CodexHelperStart {
    /// The start as the contract holds it; a value it refuses, one holding NUL or one over the cap,
    /// reads as none, never cut.
    pub(crate) fn new(
        name: Option<String>,
        role: Option<String>,
        provider_path: Option<String>,
        ask: Option<String>,
        settings: CodexHelperSettings,
        multi_agent_version: CodexMultiAgentVersion,
    ) -> Self {
        let handle = |text: Option<String>| text.and_then(|text| FreeFormText::new(text).ok());
        Self {
            name: handle(name),
            role: handle(role),
            provider_path: handle(provider_path),
            ask: ask.and_then(|ask| MessageContent::new(ask).ok()),
            settings,
            multi_agent_version,
        }
    }
}

/// How long the `thread/read` of a helper's conversation waits: for a spawned helper's names
/// before its child run starts without them, and for whether a reviewer's block on it may be
/// allowed once.
const CODEX_HELPER_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Reads a spawned or restored helper's conversation for its names and model, or a blocked one's
/// for whether it takes direct input, waiting at most [`CODEX_HELPER_READ_TIMEOUT`]; a read that
/// fails or finds no thread is logged and answers `None`.
pub(crate) async fn read_codex_helper_thread(
    record: &CodexSessionRecord,
    helper_thread_id: &str,
) -> Option<CodexThreadReading> {
    let read = match record.service.connection() {
        Ok(connection) => {
            request_thread_reading(&connection, helper_thread_id, CODEX_HELPER_READ_TIMEOUT).await
        }
        Err(error) => Err(error),
    };
    let error = match read {
        Ok(Some(reading))
            if reading
                .id
                .as_deref()
                .is_none_or(|id| id == helper_thread_id) =>
        {
            return Some(reading);
        }
        Ok(_) => None,
        Err(error) => Some(error),
    };
    tracing::warn!(
        session_id = %record.session_id,
        helper_thread_id,
        error = error.as_ref().map(|error| error as &(dyn std::error::Error + 'static)),
        "codex's helper thread read failed"
    );
    None
}

impl CodexSessionRecord {
    /// Remembers a spawn call in flight on its thread, so the helper it starts names it.
    pub(crate) fn note_spawn_call(
        &mut self,
        thread_id: &str,
        tool_call_id: &str,
        run: &CodexRowRun,
    ) {
        self.delivery
            .spawn_calls_by_thread_id
            .entry(thread_id.to_owned())
            .or_default()
            .push(CodexSpawnCall {
                tool_call_id: tool_call_id.to_owned(),
                run: run.clone(),
            });
    }

    /// Forgets a spawn call that started no helper, because it failed or started one now.
    pub(crate) fn settle_spawn_call(&mut self, thread_id: &str, tool_call_id: &str) {
        let calls = &mut self.delivery.spawn_calls_by_thread_id;
        if let Some(waiting) = calls.get_mut(thread_id) {
            waiting.retain(|call| call.tool_call_id != tool_call_id);
            if waiting.is_empty() {
                calls.remove(thread_id);
            }
        }
    }

    /// What `thread_id` is to the session's helpers.
    pub(crate) fn child_run_on(&self, thread_id: &str) -> ChildRunLookup {
        let Some(child) = self.delivery.child_run_by_thread_id.get(thread_id) else {
            // A resting helper's rows before its next run opens go on no run, never the lead's.
            return if self
                .delivery
                .resting_helper_by_thread_id
                .contains_key(thread_id)
            {
                ChildRunLookup::Unstarted
            } else {
                ChildRunLookup::NotAHelper
            };
        };
        let Some(bound) = &child.bound else {
            return ChildRunLookup::Unstarted;
        };
        ChildRunLookup::Bound {
            run: CodexRowRun {
                session_id: self.session_id,
                run_id: bound.child_run_id,
                agent_id: child.agent_id,
                binding_id: child.binding_id.clone(),
            },
            start_row_event_id: bound.start_row_event_id.clone(),
        }
    }
}

impl CodexFrameDelivery {
    /// Starts the child run of a helper Codex spawned on `child_thread_id` by the call
    /// `spawn_call_id`: beneath the run whose noted spawn call on the parent thread has that id,
    /// else the parent helper's own child run, else the session's one live run, as `helper_start`
    /// names it, and routes its run to its conversation, which an interrupt of the run
    /// reaches. Its rows name `spawn_call_id` as their call whichever run it starts beneath. A
    /// helper whose parent run cannot be told, or beneath a helper that never started, is left
    /// unstarted, since no run can own it.
    pub(crate) async fn start_child(
        &self,
        record: &mut CodexSessionRecord,
        child_thread_id: &str,
        parent_thread_id: &str,
        subagent_id: &str,
        spawn_call_id: Option<&str>,
        helper_start: CodexHelperStart,
    ) {
        // A helper id the transcript cannot hold names no helper a row could show.
        let Ok(subagent_id) = SubagentId::new(subagent_id.to_owned()) else {
            return;
        };
        let spawn_call = spawn_call_id.and_then(|spawn_call_id| {
            record
                .delivery
                .spawn_calls_by_thread_id
                .get(parent_thread_id)?
                .iter()
                .find(|call| call.tool_call_id == spawn_call_id)
                .cloned()
        });
        if let Some(spawn_call) = &spawn_call {
            record.settle_spawn_call(parent_thread_id, &spawn_call.tool_call_id);
        }
        let parent_child = record.delivery.child_run_by_thread_id.get(parent_thread_id);
        // The helper running on the parent thread is this helper's parent, whichever run it is
        // started beneath.
        let parent_subagent_id = parent_child.map(|parent| parent.subagent_id.clone());
        let (agent_id, binding_id, parent_run_id) = if let Some(spawn_call) = &spawn_call {
            (
                spawn_call.run.agent_id,
                spawn_call.run.binding_id.clone(),
                Some(spawn_call.run.run_id),
            )
        } else if let Some(parent) = parent_child {
            let parent_run_id = parent.bound.as_ref().map(|bound| bound.child_run_id);
            (parent.agent_id, parent.binding_id.clone(), parent_run_id)
        } else if parent_thread_id == record.thread_id {
            let Some(lead) = self.lead_row_run(record) else {
                return;
            };
            (lead.agent_id, lead.binding_id, Some(lead.run_id))
        } else {
            // An unbound or resting helper cannot lend its descendant to the lead.
            return;
        };
        let mut child = CodexChildRun {
            mcp_generation: record
                .mcp_proxy_for_thread(Some(parent_thread_id))
                .map(CodexProxy::generation),
            admission: None,
            hook_turn_id: None,
            turn_cap: record
                .thread_settings
                .helper_definition(
                    helper_start
                        .role
                        .as_ref()
                        .map(sidekicks_contracts::wire::text::FreeFormText::as_str),
                )
                .and_then(|agent| agent.turn_cap),
            role: helper_start
                .role
                .as_ref()
                .map(|name| name.as_str().to_owned()),
            bound: None,
            agent_id,
            binding_id,
            subagent_id,
            parent_tool_call_id: spawn_call_id.map(str::to_owned),
            parent_thread_id: parent_thread_id.to_owned(),
            multi_agent_version: helper_start.multi_agent_version,
        };
        if let Some(parent_run_id) = parent_run_id {
            child.bound = self
                .deliver_child_start(
                    record,
                    child_thread_id,
                    &mut child,
                    parent_run_id,
                    parent_subagent_id,
                    helper_start,
                    true,
                    None,
                    ITEM_COMPLETED_METHOD,
                )
                .await;
        }
        bind_codex_helper_run(
            record,
            &self.dependencies.run_routes,
            child_thread_id.to_owned(),
            child,
        );
    }

    /// Ends the child run of a helper whose turn ended, with the `subagent.completed` row, after
    /// the asks that turn still held and the pieces it still had waiting; `turn_params` is that
    /// turn's `turn/completed` params and `turn_members` the same params read as an object. A
    /// helper stopped at its token limit ends stopped for it unless its turn failed, and an end
    /// after the daemon's interrupt of the helper's run says it is that interrupt's; the run's
    /// helper route goes with it, and the helper rests until a later message opens its next run.
    pub(crate) async fn complete_child(
        &self,
        record: &mut CodexSessionRecord,
        child_thread_id: &str,
        turn_params: &RawValue,
        turn_members: &serde_json::Map<String, serde_json::Value>,
    ) {
        let turn = turn_members
            .get("turn")
            .and_then(serde_json::Value::as_object);
        let turn_id = turn.and_then(|turn| read_non_empty_string(turn, "id"));
        if let Some(turn_id) = turn_id {
            self.withdraw_ended_turn_asks(record, child_thread_id, turn_id);
        }
        // Every other warning is answered by the review that follows it, so one still waiting as
        // a helper's turn ends interrupted is the one Codex's reviewer sent as it stopped the turn.
        let is_stopped_by_codex = turn
            .and_then(|turn| turn.get("status"))
            .and_then(serde_json::Value::as_str)
            .and_then(CodexTurnStatus::read)
            == Some(CodexTurnStatus::Interrupted);
        if let Some(turn_id) = turn_id {
            self.finish_prose_turn(record, child_thread_id, turn_id)
                .await;
        }
        if let ChildRunLookup::Bound {
            run,
            start_row_event_id,
        } = record.child_run_on(child_thread_id)
        {
            self.flush_run_rows(record, run.run_id).await;
            self.finish_reroute(record, child_thread_id).await;
            let flag = end_codex_review_turn(
                &mut record.delivery,
                child_thread_id,
                start_row_event_id,
                turn_id,
                is_stopped_by_codex.then_some(run),
            );
            if let Some(flag) = flag {
                self.send_review_flag(record, flag).await;
            }
        }
        if let Some(turn_id) = turn_id {
            record.delivery.forget_turn_items(child_thread_id, turn_id);
        }
        self.finish_child(record, child_thread_id, turn_id, Ok(turn_params))
            .await;
    }

    // A helper admitted before a direct start also needs its route and row
    // settled if the request never starts. Only Codex can report a real turn end.
    async fn finish_child(
        &self,
        record: &mut CodexSessionRecord,
        child_thread_id: &str,
        turn_id: Option<&str>,
        completion: Result<&RawValue, &CodexError>,
    ) {
        record.delivery.forget_helper_run_marks(child_thread_id);
        let Some(mut child) = record
            .delivery
            .child_run_by_thread_id
            .remove(child_thread_id)
        else {
            return;
        };
        record.delivery.helper_waits.forget_helper(child_thread_id);
        // A replay of this start cannot open the helper's next run, even if
        // the only frame we observed before it rested was the completion.
        if let Some(turn) = turn_id
            && child.hook_turn_id.as_deref() == Some(turn)
        {
            record.unechoed_steers_by_turn_id.remove(turn);
        }
        child.hook_turn_id = turn_id.map(str::to_owned);
        if let Some(admission) = &child.admission {
            record.helper_openings.remove(&admission.run_id);
        }
        let was_admitted = child.admission.is_some();
        let _delivery = child
            .admission
            .as_mut()
            .and_then(|admission| admission.delivery.take());
        if completion.is_err() {
            child.admission = None;
        }
        let settled = child.bound.take().map(|bound| {
            let row = subagent_row(
                record,
                &child,
                bound.parent_run_id,
                Some(bound.child_run_id),
            );
            (bound, row, child.binding_id.clone())
        });
        record
            .delivery
            .resting_helper_by_thread_id
            .insert(child_thread_id.to_owned(), child);
        let Some((bound, completed, binding_id)) = settled else {
            return;
        };
        let helper_route = self
            .dependencies
            .run_routes
            .retire_helper_run(bound.child_run_id);
        let is_stopped_at_token_limit = self
            .dependencies
            .stopped_helpers
            .is_stopped_at_token_limit(record.session_id, child_thread_id);
        let row = InboundDelivery::SessionRow {
            binding: DeliveryBinding {
                binding_id: binding_id.clone(),
                operation: None,
            },
            row: LateAppendableRow::AgentSubagentCompleted(completed),
            content: None,
        };
        let method = if completion.is_ok() {
            TURN_COMPLETED_METHOD
        } else {
            TURN_START_METHOD
        };
        self.send(record, row, method).await;
        let mut change = match completion {
            Ok(turn) => compose_codex_child_terminal(
                bound.child_run_id,
                turn.get(),
                &mut self.lock_diagnostics(),
            ),
            Err(error) if was_admitted => failed_codex_run(bound.child_run_id, error),
            // A setup refusal already ended the run.
            Err(_) => return,
        };
        // The limit's stop interrupts the helper's turn, which may still finish first; a failure
        // keeps its own words.
        if is_stopped_at_token_limit
            && matches!(
                change.entry,
                RunStateEntry::Completed { .. } | RunStateEntry::Interrupted { .. }
            )
        {
            change.entry = RunStateEntry::Stopped {
                intended_close: None,
                trigger: Some(StopTrigger::TokenLimit),
            };
        }
        let end = InboundDelivery::RunLifecycle {
            binding: DeliveryBinding {
                binding_id: binding_id.clone(),
                operation: Some(DeliveryOperation {
                    correlation_key: child_thread_id,
                    is_opening: false,
                }),
            },
            turn_end: sidekicks_provider::run::turn_end::ProviderTurnEnd::for_helper(
                bound.turn_number,
                &change.entry,
            ),
            change,
            is_daemon_interrupt_end: helper_route
                .is_some_and(|route| route.is_interrupted_by_daemon),
        };
        self.send(record, end, method).await;
        if completion.is_ok()
            && let Some(hook) =
                crate::hooks::agents::AgentHookTarget::on(record, Some(child_thread_id))
        {
            hook.notify_idle(bound.child_run_id, binding_id);
        }
    }

    // The lead's one live run, on its binding; `None` while no run or several run.
    fn lead_row_run(&self, record: &CodexSessionRecord) -> Option<CodexRowRun> {
        let run_id = record.sole_active_run()?;
        let lead = self.dependencies.run_routes.binding_for(run_id)?;
        Some(CodexRowRun {
            session_id: record.session_id,
            run_id,
            agent_id: lead.agent_id,
            binding_id: lead.binding_id,
        })
    }

    // The child run, naming the helper as `helper_start` names it and its parent helper
    // `parent_subagent_id`, and its `subagent.started` row, which names the child run the engine
    // started first; the child's start once the run engine started or refused it, `None` when it
    // absorbed it. A refused helper keeps its ended run, which absorbs its rows, and its
    // running turn is interrupted, as each turn it starts after is, and its tool calls are denied
    // with the refusal's sentence. `method` is the frame the start was read off.
    #[expect(
        clippy::too_many_arguments,
        reason = "each is one fact of the start, read where the caller found the helper"
    )]
    async fn deliver_child_start(
        &self,
        record: &mut CodexSessionRecord,
        child_thread_id: &str,
        child: &mut CodexChildRun,
        parent_run_id: RunId,
        parent_subagent_id: Option<SubagentId>,
        mut helper_start: CodexHelperStart,
        is_launch: bool,
        direct: Option<Box<DirectHelperInput>>,
        method: &str,
    ) -> Option<CodexBoundChildRun> {
        // Keep a granted start through the append. A resumed thread can
        // identify the recipient even when Codex omitted the message id.
        let opening = direct
            .is_none()
            .then(|| {
                self.dependencies.run_routes.take_helper_opening(
                    parent_run_id,
                    &child.parent_thread_id,
                    child.parent_tool_call_id.as_deref(),
                    child_thread_id,
                )
            })
            .flatten();
        if child.multi_agent_version == CodexMultiAgentVersion::V1
            && child.role.is_none()
            && opening.as_ref().is_some_and(|call| call.unnamed_nonfork)
            && record.thread_settings.effective_helper_policy().is_some()
            && let Some(definition) = record.thread_settings.helper_definition(Some(DEFAULT_ROLE))
        {
            child.role = Some(definition.name.clone());
            child.turn_cap = definition.turn_cap;
            helper_start.role =
                Some(FreeFormText::new(definition.name.clone()).expect("a default role"));
        }
        // A V2 launch carries the normalized task name in place of a prompt.
        let task = match helper_start.multi_agent_version {
            CodexMultiAgentVersion::V2 => helper_start.ask.clone(),
            CodexMultiAgentVersion::V1 => None,
        };
        let defaults = record
            .thread_settings
            .helper_definition(child.role.as_deref());
        let settings = helper_start.settings.into_run_settings();
        let start = InboundDelivery::ChildRun {
            direct,
            binding: DeliveryBinding {
                binding_id: child.binding_id.clone(),
                operation: Some(DeliveryOperation {
                    correlation_key: child_thread_id,
                    is_opening: true,
                }),
            },
            parent_run_id,
            subagent: ChildRunSubagent {
                subagent_id: child.subagent_id.clone(),
                parent_subagent_id,
                name: helper_start.name,
                role: helper_start.role,
                provider_path: helper_start.provider_path,
                ask: helper_start.ask,
                model_id: settings.model_id,
                effort: settings.effort,
                setting_sources: settings.setting_sources,
                start_call_id: start_call_id(child),
            }
            .with_saved_defaults(
                defaults.and_then(|agent| agent.model.as_ref()),
                defaults.and_then(|agent| agent.effort.as_ref()),
            ),
        };
        child.admission = None;
        let mut turn_number = None;
        let child_run_id = match self.send(record, start, method).await {
            Some(InboundOutcome::ChildRunStarted { run_id, delivery }) => {
                let mut admission = HelperAdmission::new(run_id);
                admission.delivery = Some(delivery);
                child.admission = Some(admission);
                turn_number = sidekicks_provider::port::run_host::AgentRounds::open_helper(
                    self.dependencies.engine.as_ref(),
                    run_id,
                    child.turn_cap,
                )
                .await;
                Some(run_id)
            }
            Some(InboundOutcome::ChildRunRefused { run_id, reason }) => {
                // A direct start asks the engine first. It has no running turn to
                // interrupt and a later turn on this thread is not this request's.
                if method != TURN_START_METHOD {
                    self.dependencies.stopped_helpers.stop_running(
                        record,
                        child_thread_id,
                        run_id,
                        child.hook_turn_id.clone(),
                        HelperStopReason::SetupRefused { refusal: reason },
                    );
                }
                Some(run_id)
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
            )
            | None => None,
        };
        let started_row = InboundDelivery::SessionRow {
            binding: DeliveryBinding {
                binding_id: child.binding_id.clone(),
                operation: None,
            },
            row: LateAppendableRow::AgentSubagentStarted(SubagentLifecyclePayload {
                is_launch,
                task,
                ..subagent_row(record, child, parent_run_id, child_run_id)
            }),
            content: None,
        };
        let start_row_event_id = self
            .send(record, started_row, method)
            .await
            .and_then(|outcome| outcome.event_id().cloned());
        Some(CodexBoundChildRun {
            turn_number,
            child_run_id: child_run_id?,
            parent_run_id,
            start_row_event_id,
        })
    }
}

fn start_call_id(child: &CodexChildRun) -> Option<ToolCallId> {
    child
        .parent_tool_call_id
        .clone()
        .and_then(|id| ToolCallId::new(id).ok())
}

// A helper's `subagent.*` row, on the run it was started beneath, naming its own run
// `child_run_id` where the engine started one.
fn subagent_row(
    record: &CodexSessionRecord,
    child: &CodexChildRun,
    parent_run_id: RunId,
    child_run_id: Option<RunId>,
) -> SubagentLifecyclePayload {
    SubagentLifecyclePayload {
        session_id: record.session_id,
        run_id: parent_run_id,
        provider: DESCRIPTOR.provider_id(),
        subagent_id: child.subagent_id.clone(),
        child_run_id,
        parent_tool_call_id: start_call_id(child),
        is_launch: false,
        task: None,
        source_epoch: None,
        source_position: None,
    }
}

#[cfg(test)]
mod tests;
