//! A workflow step creates its own agent, run and opening in one queue write. Only that run
//! takes the opening. Its gate position and the workflow driver's observations have one lifetime.

use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::Value;
use sidekicks_agent::definition::run_start_resolution::{AgentResolutionTarget, resolve_agent};
use sidekicks_contracts::agent::definition::AgentDefinitionId;
use sidekicks_contracts::agent::definition::binding::AgentBindingOverrides;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::agent::tree::AgentTreeMember;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageContent, QueueItemDeliveryFailureCause, QueueItemId};
use sidekicks_contracts::run::queued::{
    AgentRunQueuedNewState, AgentRunQueuedPayload, ChildRunProvenance,
    RunQueuedResolvedAgentPayload, WorkflowAgentOpening, WorkflowTeamMember,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::params_and_results::LeadReadParams;
use sidekicks_provider::driver::run_control::InterruptRunRequest;
use sidekicks_provider::driver::session_control::{StartingLevel, permission_level_not_offered};
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_session::directory::provider_port::SessionProviderOpening;
use sidekicks_session::driver_resolution::resolve_admitted_account;
use sidekicks_session::queue_store::{
    NewQueueItem, QueueItemBody, QueueItemOutcome, QueueItemRecord, QueueMessageBody,
    RecordedQueueItemState,
};
use sidekicks_session::run::engine::errors::RunEngineError;
use sidekicks_session::run::read::read_run_through;
use sidekicks_session::run::refusals::RunRefusal;
use sidekicks_session::run::state_change::{RunStateChange, RunWriteCompanions};
use sidekicks_session::run::stored_state_change::StoredRunStateChange;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::settle_all::settle_all;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::session_place::read_session_place;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_workflow::engine::ports::attached::AgentStepScope;
use sidekicks_workflow::engine::ports::tool_call::AttachedReceipt;
use sidekicks_workflow::engine::ports::{
    AdmissionOutcome, AgentStepOutcome, AgentStepRefusal, AgentStepRequest, AgentStepRun,
    AgentStepRunner, AgentStepStart, PortError, WorkflowNodeKey, step_timeout_error,
};
use tokio::sync::{OnceCell, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::QueueAdmission;
use super::gate::provider_work;
use crate::error::QueueError;
use crate::memory_gate::MemoryAdmissionState;
use crate::recorder::{RecordSendError, RecordedSend, SendRoute};
use crate::service::RunQueue;

mod start;
mod stored;
mod tools;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentParams {
    // General omits the selection. A broken saved reference cannot select General.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    definition: Option<AgentDefinitionId>,
    binding: Option<AgentBindingOverrides>,
    prompt: MessageContent,
    #[serde(default)]
    helpers: Vec<WorkflowTeamMember>,
    output_schema: Option<JsonRecord>,
    timeout_ms: Option<SafeInt<1>>,
}

/// The events the queue forwards to an agent step while it owns this run.
pub(super) struct WorkflowSignals {
    canceled: CancellationToken,
    status: watch::Sender<TurnStatus>,
    progress: watch::Sender<u64>,
}

#[derive(Clone, Default)]
struct TurnStatus {
    started: Option<Instant>,
    ended: Option<Result<RunState, String>>,
}

/// One admitted workflow agent and its step-scoped tool permissions.
pub(super) struct WorkflowTurn {
    parent: RunId,
    scope: AgentStepScope,
    admission: Arc<QueueAdmission>,
    driver: Arc<dyn ProviderDriver>,
    session_id: SessionId,
    run_id: RunId,
    agent: AgentSubscribeEntry,
    account: ProviderAccountId,
    opening: WorkflowAgentOpening,
    message: QueueItemRecord,
    node_key: WorkflowNodeKey,
    signals: WorkflowSignals,
    prepared: OnceCell<Arc<SessionProviderOpening>>,
    // Serialize only redeliveries of the very same native request.
    calls: KeyedLock<ClientUuid>,
}

struct AgentRun {
    turn: Arc<WorkflowTurn>,
    admitted: Mutex<watch::Receiver<Option<AdmissionOutcome>>>,
}

impl RunQueue {
    async fn run_workflow_agent(
        &self,
        request: AgentStepRequest,
        scope: AgentStepScope,
        cancel: Option<AppendCancellation>,
        receipt: Option<&AttachedReceipt>,
    ) -> Result<Box<dyn AgentStepRun>, PortError> {
        let admission = self.admission();
        let session_id = request.session_id;
        let caller = scope.caller;
        let prepare = async {
            let params: AgentParams = serde_json::from_value(Value::Object(request.params))?;
            let deps = &admission.deps;
            let mut agent = resolve_agent(
                &deps.pool,
                &deps.providers,
                AgentResolutionTarget::Run(session_id, params.definition),
                params.binding,
            )
            .await
            .map_err(|error| AgentStepRefusal(error.into_step_error()))?
            .agent;
            let (parent, reached_by) = if let Some(parent) = scope.caller {
                let caller = admission.workflow_caller(session_id, parent)?;
                agent.ancestry = caller.agent.ancestry.clone();
                agent.ancestry.push(AgentTreeMember::Agent {
                    agent_id: caller.agent.agent_id,
                });
                (parent, ChildRunProvenance::BridgeRun)
            } else {
                (
                    RunId::new(request.step.workflow_run_id.text().as_str())?,
                    ChildRunProvenance::WorkflowStep,
                )
            };
            let binding = &agent.binding;
            let driver = deps.providers.lookup(&binding.provider_name)?;
            let account = resolve_admitted_account(
                &deps.provider_accounts,
                &binding.provider_name,
                binding.provider_account_id.clone(),
            )
            .await?;
            let permission_level = if request.permission_level == PermissionLevel::Reviewed {
                let lead = driver
                    .read_lead(LeadReadParams {
                        requested_level: Some(request.permission_level),
                        place: deps
                            .pool
                            .read(ReadLength::Short, move |reader| {
                                Ok::<_, PortError>(read_session_place(reader, &session_id)?)
                            })
                            .await?,
                        provider_account_id: account.clone(),
                        working_folder: Some(request.working_folder.clone()),
                        model_id: Some(binding.model_id.clone()),
                        larger_window: binding.larger_window,
                        auto_compact_percent: None,
                    })
                    .await?
                    .response;
                StartingLevel::confirmed_level(
                    request.permission_level,
                    &lead.modes,
                    lead.sandbox_unavailable_reason.is_none(),
                )
                .ok_or_else(|| permission_level_not_offered(request.permission_level))?
            } else {
                request.permission_level
            };
            let run_id = RunId::try_from(mint_uuid_v7())?;
            let message_id = QueueItemId::try_from(mint_uuid_v7())?;
            let opening = WorkflowAgentOpening {
                step: request.step,
                message_id,
                working_folder: FilesystemPath::new(
                    request
                        .working_folder
                        .into_os_string()
                        .into_string()
                        .map_err(|_path| "the workflow directory is not Unicode")?,
                )?,
                permission_level,
                helpers: params.helpers,
                output_schema: params.output_schema,
                timeout_ms: params.timeout_ms,
            };
            let prepared = admission
                .prepare_agent(
                    session_id,
                    &agent,
                    account.clone(),
                    &opening,
                    scope.tools.as_deref(),
                )
                .await?;
            if let Some(caller) = scope.caller {
                admission.workflow_caller(session_id, caller)?;
            }
            let queued =
                AgentRunQueuedPayload::ResolvedAgent(Box::new(RunQueuedResolvedAgentPayload {
                    session_id,
                    run_id,
                    run_version: SafeInt::ZERO,
                    new_state: AgentRunQueuedNewState::Value,
                    agent_id: None,
                    provider_child: None,
                    parent_run_id: Some(parent),
                    reached_by: Some(reached_by),
                    resolved_agent: agent.clone(),
                    workflow: Some(opening.clone()),
                    effective_run_config: admission.lead_run_config(session_id).await?,
                    admitted_model_family: None,
                    admitted_provider_account_id: account.clone(),
                }));
            let item = NewQueueItem {
                id: message_id,
                session_id,
                child_handle: None,
                target_run_id: run_id,
                body: QueueItemBody::Message(QueueMessageBody::words(params.prompt)),
                device_id: None,
                request_digest: receipt.map(|receipt| receipt.digest.clone()),
                client_idempotency_key: receipt.map(|receipt| receipt.key.clone()),
                replaces_queue_item_id: None,
                now: WireInstant::now(),
            };
            let send = RecordedSend {
                cancel_before_queue: cancel.clone(),
                first_send: None,
                release: None,
                verdict: None,
                mentions: Vec::new(),
                spend_limit: None,
                item,
                route: SendRoute::NewRun {
                    queued,
                    retry_turn: None,
                },
                retries: None,
                attachments: Vec::new(),
            };
            let attach = move |admission, message| WorkflowTurn {
                admission,
                driver,
                session_id,
                run_id,
                agent,
                account,
                opening,
                message,
                node_key: request.node_key,
                parent,
                scope,
                signals: WorkflowSignals::default(),
                prepared: OnceCell::new_with(Some(Arc::new(prepared))),
                calls: KeyedLock::new(),
            };
            Ok::<_, PortError>((send, attach))
        };
        let (send, attach) = match &cancel {
            Some(guard) => guard.prepare(prepare).await.ok_or(QueueError::Canceled)??,
            None => prepare.await?,
        };
        // Count attached agents under the same hold as native and bridge starts.
        // Main steps have their own tree. Never hold the session lock at the memory gate.
        let hold = if let Some(parent) = caller {
            let guard = cancel.as_ref().ok_or("The workflow tool has no caller.")?;
            Some(
                guard
                    .prepare(async {
                        let hold = admission.deps.session_lock.hold_checked(session_id).await?;
                        admission.workflow_caller(session_id, parent)?;
                        admission.check_child_start(&hold, parent, None).await?;
                        Ok::<_, PortError>(hold)
                    })
                    .await
                    .ok_or(QueueError::Canceled)??,
            )
        } else {
            None
        };
        // A queued opening belongs to the workflow, even if the caller has since left.
        let message =
            admission
                .deps
                .recorder
                .record_send(send)
                .await
                .map_err(|error| match error {
                    RecordSendError::Record(error) if cancel.is_some() => {
                        PortError::from(QueueError::Record(error))
                    }
                    error @ (RecordSendError::Record(_) | RecordSendError::Refused(_)) => {
                        error.into()
                    }
                })?;
        drop(hold);
        attach(admission, message).attach(RunState::Queued).await
    }
}

impl AgentStepRunner for RunQueue {
    fn run(
        &self,
        request: AgentStepRequest,
        scope: AgentStepScope,
    ) -> BoxFuture<'_, Result<Box<dyn AgentStepRun>, PortError>> {
        Box::pin(self.run_workflow_agent(request, scope, None, None))
    }

    fn reattach<'call>(
        &'call self,
        step: &'call WorkflowStepKey,
        scope: AgentStepScope,
    ) -> BoxFuture<'call, Result<Option<Box<dyn AgentStepRun>>, PortError>> {
        Box::pin(async move {
            let Some((turn, state)) =
                stored::read_turn(self.admission(), step.clone(), scope, None).await?
            else {
                return Ok(None);
            };
            turn.attach(state).await.map(Some)
        })
    }
}

impl QueueAdmission {
    /// Reports this run's turn ends and tool calls to the workflow only while it is attached.
    pub(crate) fn note_workflow_progress(&self, run_id: RunId) {
        if let Some(turn) = self
            .lock()
            .workflows
            .get(&run_id)
            .and_then(std::sync::Weak::upgrade)
        {
            turn.signals.progress.send_modify(|count| *count += 1);
        }
    }

    /// Returns whether this run's opening and terminal belong to the workflow driver.
    pub(crate) fn note_workflow_change(&self, change: &StoredRunStateChange) -> bool {
        let run_id = *change.run_id();
        let Some(turn) = self
            .lock()
            .workflows
            .get(&run_id)
            .and_then(std::sync::Weak::upgrade)
        else {
            return false;
        };
        let state = RunState::from(change.new_state());
        match state {
            RunState::WaitingForInput | RunState::WaitingForApproval | RunState::Paused => {
                self.park(run_id);
            }
            RunState::Running => self.resume(run_id),
            RunState::Queued
            | RunState::Starting
            | RunState::Pausing
            | RunState::Completed
            | RunState::Failed
            | RunState::Stopped
            | RunState::Interrupted => {}
        }
        turn.signals.record(state);
        true
    }
}

impl Default for WorkflowSignals {
    fn default() -> Self {
        Self {
            canceled: CancellationToken::new(),
            status: watch::Sender::new(TurnStatus::default()),
            progress: watch::Sender::new(0),
        }
    }
}

impl WorkflowSignals {
    fn record(&self, state: RunState) {
        self.status.send_modify(|status| {
            if state.is_terminal() {
                status.ended = Some(Ok(state));
            } else if !matches!(state, RunState::Queued | RunState::Starting) {
                status.started.get_or_insert_with(Instant::now);
            }
        });
    }

    async fn wait_started(&self) -> Result<Instant, PortError> {
        let mut status = self.status.subscribe();
        let started = status
            .wait_for(|status| status.started.is_some() || status.ended.is_some())
            .await?
            .started;
        started.ok_or_else(|| "the agent run ended before starting".into())
    }

    async fn wait_ended(&self) -> Result<RunState, PortError> {
        let mut status = self.status.subscribe();
        let ended = status
            .wait_for(|status| status.ended.is_some())
            .await?
            .ended
            .clone()
            .expect("the wait saw the turn end");
        ended.map_err(Into::into)
    }
}

impl WorkflowTurn {
    async fn attach(self, state: RunState) -> Result<Box<dyn AgentStepRun>, PortError> {
        let turn = Arc::new(self);
        {
            let mut active = turn.admission.lock();
            let Entry::Vacant(entry) = active.workflows.entry(turn.run_id) else {
                return Err("the workflow run already has an attached step".into());
            };
            entry.insert(Arc::downgrade(&turn));
        }
        let handle = AgentRun {
            turn,
            admitted: Mutex::new(watch::channel(Some(AdmissionOutcome::Admitted)).1),
        };
        if state == RunState::Queued {
            handle.enqueue(false).await?;
        } else {
            // Subscribe before the last read, so an end concurrent with recovery cannot be lost.
            let current = handle.turn.state().await?;
            handle.turn.signals.record(current);
        }
        Ok(Box::new(handle))
    }

    async fn state(&self) -> Result<RunState, PortError> {
        Ok(
            read_run_through::<QueueError>(&self.admission.deps.pool, self.run_id)
                .await?
                .ok_or("the agent run is absent")?
                .state,
        )
    }

    async fn stop(&self) -> Result<(), PortError> {
        self.signals.canceled.cancel();
        let admission = &self.admission;
        // Withdraw a wait before joining its task. Once admitted, keep the reservation until
        // the driver's call returns and the process peak has been recorded.
        if admission
            .lock()
            .places
            .get(&self.run_id)
            .is_some_and(|place| place.state() == MemoryAdmissionState::Waiting)
        {
            admission.release(self.run_id);
        }
        admission.settled(self.run_id).await;
        let state = self.state().await?;
        if state == RunState::Queued {
            let hold = admission
                .deps
                .session_lock
                .hold_session(self.session_id)
                .await;
            let outcomes = admission
                .read_waiting(self.run_id)
                .await?
                .into_iter()
                .map(|item| (item, QueueItemOutcome::Canceled))
                .collect();
            admission
                .stop_emptied_run(&hold, self.run_id, outcomes, Vec::new())
                .await?;
            return Ok(());
        }
        if !state.is_terminal() {
            self.driver
                .interrupt_run(InterruptRunRequest {
                    run_id: self.run_id,
                    reason: None,
                })
                .await?;
        }
        if !self.state().await?.is_final() {
            let stopped = RunStateEntry::Stopped {
                intended_close: None,
                trigger: None,
            };
            match admission
                .deps
                .engine
                .transition(
                    RunStateChange::new(self.run_id, stopped),
                    RunWriteCompanions::default(),
                )
                .await
            {
                Ok(_) => {}
                Err(RunEngineError::Refused(
                    RunRefusal::InvalidTransition { .. } | RunRefusal::AlreadyEnded { .. },
                )) if self.state().await?.is_final() => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    async fn failed_start(&self, error: &PortError) -> Result<(), QueueError> {
        let admission = &self.admission;
        let state = read_run_through::<QueueError>(&admission.deps.pool, self.run_id).await?;
        if state.is_some_and(|run| run.state == RunState::Queued) {
            admission
                .fail_queued_start(self.session_id, self.run_id, error.as_ref())
                .await?;
        } else if let Some(opening) = admission.read_item(&self.message).await?
            && matches!(opening.state, RecordedQueueItemState::Queued)
        {
            admission
                .record_failed_opening(
                    &opening,
                    error.as_ref(),
                    QueueItemDeliveryFailureCause::StartFailed,
                )
                .await?;
        }
        Ok(())
    }

    async fn close(&self) -> Result<(), PortError> {
        self.admission.settled(self.run_id).await;
        let place = self.admission.lock().starting_place(self.run_id);
        let peak = if let Some(place) = place
            && let Some(process_id) = self.driver.agent_process_id(self.agent.agent_id)
        {
            let workspace = self
                .prepared
                .get()
                .and_then(|opening| opening.workspace.as_deref());
            if let Some(sidekicks_contracts::place::Place::Wsl(guest)) =
                workspace.and_then(|workspace| workspace.place.as_ref())
            {
                // A read failure must not bypass close_agent_run or release of the reservation.
                async {
                    use sidekicks_workflow::engine::ports::StepAdmissionTicket as _;
                    let reading = sidekicks_platforms::wsl::request_if_running::<Option<u64>>(
                        self.scope.processes.spawner()?,
                        guest,
                        &sidekicks_workflow::wsl::Request::ProcessPeak(process_id),
                    )
                    .await?;
                    if let Some(bytes) = reading.flatten() {
                        place.observe_peak_bytes(bytes)?;
                    }
                    Ok::<(), PortError>(())
                }
                .await
            } else {
                place
                    .observe_process_peak(process_id)
                    .await
                    .map_err(PortError::from)
            }
        } else {
            Ok(())
        };
        let closed = self
            .driver
            .close_agent_run(self.run_id)
            .await
            .map_err(PortError::from);
        self.admission.release(self.run_id);
        settle_all((peak, closed), "closing a workflow agent run")
            .map_err(|error| error.to_string())?;
        Ok(())
    }
}

impl AgentRun {
    async fn enqueue(&self, is_continue: bool) -> Result<(), PortError> {
        let turn = &self.turn;
        let admission = &turn.admission;
        let starts_process = turn
            .driver
            .starts_agent_process(
                turn.agent.agent_id,
                turn.account.clone(),
                turn.prepared.get().map(|opening| &opening.create_params),
            )
            .await;
        let work = provider_work(
            &admission.deps.providers,
            &turn.agent.binding.provider_name,
            !starts_process,
            Some(turn.node_key.as_str().to_owned()),
        )?;
        let done = admission
            .begin(turn.run_id)
            .ok_or("the run is already starting")?;
        turn.signals.status.send_replace(TurnStatus::default());
        let (outcome, admitted) = watch::channel(None);
        *lock(&self.admitted) = admitted;
        let mut stopping = admission.stopping.subscribe();
        let turn = Arc::clone(turn);
        admission.tasks.spawn(async move {
            let admission = &turn.admission;
            let reserve = async {
                let mut spend = admission.watch_spend(turn.session_id);
                if !admission
                    .wait_for_spend(turn.session_id, turn.run_id, &mut spend)
                    .await?
                {
                    return Ok(false);
                }
                let Some(mut admitted) = admission.enter_gate(turn.run_id, work, starts_process)
                else {
                    return Ok(false);
                };
                let placed = admitted
                    .wait_for(Option::is_some)
                    .await
                    .is_ok_and(|result| *result == Some(AdmissionOutcome::Admitted));
                if !placed {
                    return Ok(false);
                }
                admission
                    .wait_for_spend(turn.session_id, turn.run_id, &mut spend)
                    .await
            };
            let ready = tokio::select! {
                biased;
                () = turn.signals.canceled.cancelled() => Ok(false),
                _ = stopping.wait_for(|stopping| *stopping) => Ok(false),
                result = reserve => result,
            };
            let result = match ready {
                Ok(true) => {
                    outcome.send_replace(Some(AdmissionOutcome::Admitted));
                    turn.start(is_continue).await
                }
                Ok(false) => {
                    admission.release(turn.run_id);
                    turn.signals.status.send_modify(|status| {
                        status
                            .ended
                            .get_or_insert_with(|| Err("the agent run left the queue".to_owned()));
                    });
                    Ok(())
                }
                Err(error) => Err(error.into()),
            };
            if let Err(error) = result {
                let mut detail = describe_error(error.as_ref());
                if let Err(settle) = turn.failed_start(&error).await {
                    detail = format!(
                        "{detail}. Settling the failed opening also failed: {}",
                        describe_error(&settle)
                    );
                }
                turn.signals
                    .status
                    .send_modify(|status| status.ended = Some(Err(detail)));
            }
            outcome.send_if_modified(|value| {
                if value.is_some() {
                    return false;
                }
                *value = Some(AdmissionOutcome::Withdrawn);
                true
            });
            admission.finish(turn.run_id, &done);
        });
        Ok(())
    }

    async fn finish(&self) -> Result<AgentStepOutcome, PortError> {
        let turn = &self.turn;
        loop {
            let state = if let Some(timeout) = turn.opening.timeout_ms
                && let Ok(started) = turn.signals.wait_started().await
            {
                let deadline = started + Duration::from_millis(timeout.get());
                let Ok(ended) = tokio::time::timeout_at(deadline, turn.signals.wait_ended()).await
                else {
                    turn.stop().await?;
                    return Ok(AgentStepOutcome::Failed {
                        error: step_timeout_error(timeout.get()),
                    });
                };
                ended?
            } else {
                turn.signals.wait_ended().await?
            };
            if state != RunState::Interrupted
                || turn.signals.canceled.is_cancelled()
                || turn
                    .admission
                    .interrupt_trigger(turn.session_id, turn.run_id)
                    .await?
                    .as_deref()
                    != Some("spendLimit")
            {
                return turn.read_outcome(state).await;
            }
            // Free the old process and reservation before waiting for the same run's raise.
            turn.close().await?;
            self.enqueue(true).await?;
        }
    }
}

impl AgentStepRun for AgentRun {
    fn admission(&self) -> watch::Receiver<Option<AdmissionOutcome>> {
        lock(&self.admitted).clone()
    }

    fn progressed(&self) -> watch::Receiver<u64> {
        self.turn.signals.progress.subscribe()
    }

    fn started(&self) -> BoxFuture<'_, Result<AgentStepStart, PortError>> {
        Box::pin(async move {
            self.turn.signals.wait_started().await?;
            Ok(AgentStepStart {
                permission_level: self.turn.opening.permission_level,
            })
        })
    }

    fn outcome(&self) -> BoxFuture<'_, Result<AgentStepOutcome, PortError>> {
        Box::pin(async move {
            let outcome = self.finish().await;
            let closed = self.turn.close().await;
            let (outcome, ()) = settle_all((outcome, closed), "ending a workflow agent run")
                .map_err(|error| error.to_string())?;
            Ok(outcome)
        })
    }

    fn cancel(&self) -> BoxFuture<'_, Result<(), PortError>> {
        Box::pin(async move {
            let stopped = self.turn.stop().await;
            if let Err(error) = &stopped {
                self.turn.signals.status.send_modify(|status| {
                    status.ended = Some(Err(describe_error(error.as_ref())));
                });
            } else {
                self.turn.signals.record(RunState::Stopped);
            }
            let closed = self.turn.close().await;
            settle_all((stopped, closed), "canceling a workflow agent run")
                .map_err(|error| error.to_string())?;
            Ok(())
        })
    }

    fn resume(&self) -> BoxFuture<'_, Result<(), PortError>> {
        Box::pin(async move { self.enqueue(true).await })
    }
}

impl Drop for AgentRun {
    fn drop(&mut self) {
        self.turn.signals.canceled.cancel();
        self.turn
            .admission
            .lock()
            .workflows
            .remove(&self.turn.run_id);
        self.turn.admission.release(self.turn.run_id);
    }
}
