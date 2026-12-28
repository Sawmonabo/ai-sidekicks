//! Per-workflow triggers. One worker serializes arms, deliveries, token rotation and disarms.
//! Only committed writes move a cursor or install a new watcher.

use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use serde::de::DeserializeOwned;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::{Port, SafeInt};
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_contracts::workflow::definition::builder::{
    WorkflowEnabledUpdateRequest, WorkflowEnabledUpdateResponse,
    WorkflowWebhookListenerReadResponse, WorkflowWebhookTokenRotateRequest,
    WorkflowWebhookTokenRotateResponse,
};
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowVersionId,
};
use sidekicks_contracts::workflow::definition::methods::{
    WorkflowEnabledUpdate, WorkflowWebhookListenerRead, WorkflowWebhookTokenRotate,
};
use sidekicks_contracts::workflow::run::trigger::{
    WorkflowMissedFire, WorkflowMissedFirePolicy, WorkflowTriggerKind,
};
use sidekicks_contracts::workflow::subscription::WorkflowScheduleChange;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_policy::authorizer::{Authorizer, PolicyDecision};
use sidekicks_policy::workflow_start::WorkflowAction;
use sidekicks_std::scheduler::{JobCondition, ScheduledJobHandle, Scheduler};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::{SessionEventAppender, SessionEventDraft};
use sidekicks_store::events::session::followers::SessionEventFollowers;
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use sidekicks_store::machine::registry::MachineRegistry;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use self::store::Definition;
use crate::definitions::library::WorkflowLibrary;
use crate::engine::{SessionForWorkflow, WorkflowEngine, WorkflowPlacement};
use crate::not_found::WorkflowNotFound;

mod chains;
mod delivery;
mod events;
mod files;
mod paused;
pub(crate) mod schedule;
mod store;
mod webhook;
pub(crate) use paused::QueuedStarts;
pub(crate) use store::{disarm_statements, trigger_config_hash};
pub use webhook::intake::{
    SessionHookDelivery, SessionHookOutcome, SessionHooks, WebhookDeliveryId, WebhookDigest,
};

/// Cached reads of definitions, runs, events, held fires, pending cards,
/// paused starts and webhooks.
pub(crate) const TRIGGER_STATEMENT_CAPACITY: usize = 11;

/// Services a trigger uses after recovery, shared with the workflow engine.
pub struct TriggerServices {
    /// The first unreadable event in each session, if any.
    pub read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// The daemon's one set of channels to the distributions that own watched paths.
    pub spawner: sidekicks_platforms::Spawner,
    /// Session subscriptions authenticate and receive events separately from workflow starts.
    pub session_hooks: Arc<dyn SessionHooks>,
    /// The engine owning this daemon's run admission and start policy.
    pub engine: Arc<WorkflowEngine>,
    /// The durable definitions, cursors and event log.
    pub pool: Arc<DatabaseReadPool>,
    /// Writes that carry no event.
    pub writer: Arc<DatabaseWriter>,
    /// Arms and starts are judged as the owner.
    pub machines: Arc<MachineRegistry>,
    /// The policy for arming.
    pub authorizer: Arc<Authorizer>,
    /// The daemon's wall clock and wake handling.
    pub scheduler: Arc<Scheduler>,
    /// Committed events only.
    pub followers: Arc<SessionEventFollowers>,
    /// Appends an arming together with the trigger row.
    pub appender: Arc<SessionEventAppender>,
}

/// The fired event and cursor updates committed with a run's start.
pub(crate) struct FireReceipt {
    /// The run which owns this occurrence and, for direct calls, the webhook receipt.
    pub(crate) run_id: sidekicks_contracts::workflow::run::id::WorkflowRunId,
    /// The recovery decision saved with the occurrence, including during a pause.
    pub(crate) missed_fire: Option<WorkflowMissedFire>,
    /// A fired occurrence, ordered immediately before its started run.
    pub(crate) event: SessionEventDraft,
    /// Cursor changes and any pending fire dropped when the run starts.
    pub(crate) statements: Vec<WriteStatement>,
}

/// Controls handed to the method registry and daemon startup.
#[derive(Clone)]
pub struct WorkflowTriggers {
    /// The workflow screen and the trigger worker see the same committed session events.
    pub(crate) followers: Arc<SessionEventFollowers>,
    commands: mpsc::Sender<Command>,
    pool: Arc<DatabaseReadPool>,
    listener: watch::Receiver<Option<webhook::Binding>>,
    configured_port: Arc<dyn Fn() -> (Port, u64) + Send + Sync>,
    ready: Arc<Notify>,
    sessions: watch::Sender<Option<Arc<dyn SessionForWorkflow>>>,
}

/// The switch receipt and the next occurrence at the time the worker applied it.
pub(crate) struct EnableOutcome {
    /// The public switch response.
    pub(crate) response: WorkflowEnabledUpdateResponse,
    /// The armed schedule's next fire, absent for other triggers and disarms.
    pub(crate) next_fire: Option<WireInstant>,
}

// A concurrent save invalidates this attempt. Recovery must retry the latest
// settings without disarming them, even if only the provider changed.
enum ArmOutcome {
    Armed(Option<WireInstant>),
    Changed,
}

enum Command {
    Enable(
        WorkflowEnabledUpdateRequest,
        Option<WorkflowVersionId>,
        oneshot::Sender<Result<EnableOutcome, HandlerError>>,
    ),
    Rotate(
        WorkflowWebhookTokenRotateRequest,
        oneshot::Sender<Result<WorkflowWebhookTokenRotateResponse, HandlerError>>,
    ),
    Hook(webhook::Call),
}

// Only failed sources schedule a retry. Keep servicing other triggers and control requests.
const RETRY_AFTER: Duration = Duration::from_secs(5);
const WORKFLOW_CHANGED: &str = "The workflow changed. Read it again before changing its triggers.";

#[derive(Default)]
struct Retry {
    deadline: Option<Instant>,
    head: bool,
    chains: bool,
}

impl Retry {
    fn schedule(&mut self) {
        self.deadline
            .get_or_insert_with(|| Instant::now() + RETRY_AFTER);
    }
}

struct Worker {
    // A late timer or a slow rearm after a live edit is not downtime.
    resumed_at: jiff::Timestamp,
    services: TriggerServices,
    sessions: Arc<dyn SessionForWorkflow>,
    armed: HashMap<WorkflowDefinitionId, Armed>,
    changes: mpsc::Sender<files::Change>,
    retry: Retry,
    due: Arc<Notify>,
    events: Arc<Notify>,
    chains: Arc<Notify>,
    timer: Option<(jiff::Timestamp, ScheduledJobHandle)>,
    stop: CancellationToken,
}

struct Armed {
    definition: Definition,
    sessions: Arc<dyn SessionForWorkflow>,
    placement: WorkflowPlacement,
    chain_changes: Arc<Notify>,
    source: Source,
    options: delivery::Options,
    retry: bool,
}

/// Only one source can drive an armed definition. Direct starts need no watcher or timer.
enum Source {
    Direct,
    Schedule(schedule::Schedule),
    Files(Box<files::Watch>),
    Events(Arc<events::Filter>),
}

fn parameters<T: DeserializeOwned>(params: &JsonRecord) -> Result<T, String> {
    serde_json::to_value(params)
        .and_then(serde_json::from_value)
        .map_err(|error| error.to_string())
}

/// Checks an authored schedule, including whether its next date can be represented.
pub fn validate_schedule(params: &JsonRecord) -> Result<(), String> {
    if schedule::is_off(params) {
        return Ok(());
    }
    let now = jiff::Timestamp::now();
    schedule::Schedule::read(params)?.next(now, now)?;
    Ok(())
}

fn unarmable(reason: impl Into<String>) -> HandlerError {
    DomainError::new(reason.into(), RefusalCode::WorkflowTriggerUnarmable).into()
}

impl WorkflowTriggers {
    /// Creates a bounded inbox. The worker opens the configured loopback port and restores
    /// trigger rows only after startup releases it.
    pub fn launch<Configuration: Send + Sync + 'static>(
        services: TriggerServices,
        port: watch::Receiver<Configuration>,
        port_of: fn(&Configuration) -> (Port, u64),
        stop: CancellationToken,
    ) -> (Self, JoinHandle<()>) {
        let (commands, receiver) = mpsc::channel(64);
        let (status, listener) = watch::channel(None);
        let configured = port.clone();
        let ready = Arc::new(Notify::new());
        let (sessions, mut attached) = watch::channel(None);
        let handle = Self {
            followers: Arc::clone(&services.followers),
            commands: commands.clone(),
            pool: Arc::clone(&services.pool),
            listener,
            configured_port: Arc::new(move || port_of(&configured.borrow())),
            ready: Arc::clone(&ready),
            sessions,
        };
        let task = tokio::spawn(async move {
            tokio::select! {
                () = stop.cancelled() => return,
                () = ready.notified() => {}
            }
            let Some(sessions) = attached.borrow_and_update().clone() else {
                tracing::error!("workflow triggers started before session creation was available");
                return;
            };
            let (changes, paths) = mpsc::channel(1024);
            let worker = Worker {
                resumed_at: jiff::Timestamp::now(),
                services,
                sessions,
                armed: HashMap::new(),
                retry: Retry::default(),
                changes,
                due: Arc::default(),
                events: Arc::default(),
                chains: Arc::default(),
                timer: None,
                stop: stop.clone(),
            };
            let (finished, results) = watch::channel(());
            let endpoint = webhook::Endpoint::new(&worker.services, commands, results, stop);
            let listener = webhook::listen(port, port_of, status, endpoint);
            tokio::join!(listener, worker.run(receiver, paths, finished));
        });
        (handle, task)
    }

    /// Releases arming after the daemon has rebuilt its projections.
    pub fn start(&self) {
        self.ready.notify_one();
    }

    /// Applies an explicit enabled switch through the same serialized path as the socket.
    pub(crate) async fn enable(
        &self,
        request: WorkflowEnabledUpdateRequest,
        selected: Option<WorkflowVersionId>,
        cancel: Option<&AppendCancellation>,
    ) -> Result<EnableOutcome, HandlerError> {
        let (send, answer) = oneshot::channel();
        let permit = self
            .commands
            .reserve()
            .await
            .map_err(|_stopped| HandlerError::Canceled)?;
        crate::agent_tools::admit(cancel)?;
        permit.send(Command::Enable(request, selected, send));
        answer.await.map_err(|_stopped| HandlerError::Canceled)?
    }

    /// Registers the enabled switch, token rotation and listener status.
    pub fn register(
        &self,
        builder: &mut MethodRegistryBuilder,
        sessions: Arc<dyn SessionForWorkflow>,
    ) -> Result<(), RegistrationError> {
        self.sessions.send_replace(Some(sessions));
        let triggers = self.clone();
        builder.register::<WorkflowEnabledUpdate, _>(move |request, _| {
            let triggers = triggers.clone();
            async move { Ok(triggers.enable(request, None, None).await?.response) }.boxed()
        })?;
        let commands = self.commands.clone();
        builder.register::<WorkflowWebhookTokenRotate, _>(move |request, _| {
            let commands = commands.clone();
            async move {
                let (send, answer) = oneshot::channel();
                commands
                    .send(Command::Rotate(request, send))
                    .await
                    .map_err(|_stopped| HandlerError::Canceled)?;
                answer.await.map_err(|_stopped| HandlerError::Canceled)?
            }
            .boxed()
        })?;
        let listener = self.listener.clone();
        let configured = Arc::clone(&self.configured_port);
        let pool = Arc::clone(&self.pool);
        builder.register::<WorkflowWebhookListenerRead, _>(move |request, _| {
            let mut listener = listener.clone();
            let configured = Arc::clone(&configured);
            let pool = Arc::clone(&pool);
            async move {
                // Read activity after any pending bind. If the port changes during that
                // read, refresh both before answering for the new setting.
                loop {
                    let binding = listener
                        .wait_for(|state| {
                            state.is_some_and(|binding| binding.setting == configured())
                        })
                        .await
                        .map_err(|_stopped| HandlerError::Canceled)?
                        .expect("the requested listener has an answer");
                    let activity = match request.definition_id {
                        None => None,
                        Some(id) => Some(
                            pool.read(ReadLength::Short, move |reader| {
                                WorkflowLibrary::new(reader).webhook(id)
                            })
                            .await?,
                        ),
                    };
                    let changed = listener.has_changed().map_err(|_| HandlerError::Canceled)?;
                    if !changed && binding.setting == configured() {
                        return Ok(WorkflowWebhookListenerReadResponse {
                            port: binding.setting.0,
                            state: binding.state,
                            activity,
                        });
                    }
                }
            }
            .boxed()
        })
    }
}

impl Worker {
    async fn run(
        mut self,
        mut commands: mpsc::Receiver<Command>,
        mut paths: mpsc::Receiver<files::Change>,
        finished: watch::Sender<()>,
    ) {
        let mut definitions = self.services.engine.watch_definition_changes();
        let _events = events::attach(
            &self.services.followers,
            Arc::clone(&self.events),
            Arc::clone(&self.chains),
            finished,
        );
        self.reconcile().await;
        self.events.notify_one();
        self.chains.notify_one();
        let mut comparisons = tokio::task::JoinSet::new();
        let starts = Arc::clone(&self.services.engine.starts);
        loop {
            tokio::select! {
                () = self.stop.cancelled() => break,
                position = starts.ready_fire(), if !self.retry.head => {
                    if let Err(error) = self.release_start(position).await {
                        tracing::error!(
                            error = error.as_ref() as &(dyn Error + 'static),
                            "a paused trigger could not resume"
                        );
                        self.retry.head = true;
                        self.retry.schedule();
                    }
                }
                () = files::debounce(self.retry.deadline) => {
                    let retry = std::mem::take(&mut self.retry);
                    for armed in self.armed.values_mut() {
                        armed.retry = false;
                    }
                    self.reconcile().await;
                    self.events.notify_one();
                    if retry.chains {
                        self.chains.notify_one();
                    }
                }
                command = commands.recv() => match command {
                    Some(Command::Enable(request,selected,reply)) => {
                        let answer = self.enable(request, selected).await;
                        let _unheard = reply.send(answer);
                    }
                    Some(Command::Rotate(request,reply)) => {
                        let _unheard = reply.send(webhook::rotate(&self.services,request).await);
                    }
                    Some(Command::Hook(call)) => self.webhook(call).await,
                    None => break,
                },
                changed = definitions.changed() => {
                    if changed.is_err() { break; }
                    self.reconcile().await;
                }
                () = self.due.notified() => {
                    self.timer=None;
                    self.schedules().await;
                },
                () = self.chains.notified(), if !self.retry.chains => self.resume_chains().await,
                () = self.events.notified() => self.deliver_events().await,
                Some(change) = paths.recv() => self.observe(change),
                () = files::debounce(self.file_deadline()) => self.compare_paths(&mut comparisons),
                Some(result) = comparisons.join_next_with_id(), if !comparisons.is_empty() => {
                    self.deliver_paths(result);
                }
            }
        }
        if let Some((_, timer)) = self.timer.take() {
            timer.cancel();
        }
    }

    async fn enable(
        &mut self,
        request: WorkflowEnabledUpdateRequest,
        selected: Option<WorkflowVersionId>,
    ) -> Result<EnableOutcome, HandlerError> {
        let WorkflowEnabledUpdateRequest {
            definition_id,
            enabled,
        } = request;
        let definition = self
            .services
            .definition(definition_id)
            .await
            .map_err(HandlerError::Internal)?
            .ok_or_else(|| DomainError::from(WorkflowNotFound::Definition { definition_id }))?;
        if selected.is_some_and(|selected| selected != definition.version) {
            return Err(unarmable(WORKFLOW_CHANGED));
        }
        let next_fire = if enabled {
            match self.arm(definition, false).await? {
                ArmOutcome::Armed(next) => next,
                ArmOutcome::Changed => return Err(unarmable(WORKFLOW_CHANGED)),
            }
        } else {
            self.services
                .disarm(definition_id, definition.version)
                .await?;
            self.withdraw(definition_id);
            None
        };
        self.reschedule();
        self.refresh_starts().await?;
        Ok(EnableOutcome {
            response: WorkflowEnabledUpdateResponse {
                definition_id,
                enabled,
                armed_trigger_count: SafeInt::from_usize(usize::from(enabled)),
            },
            next_fire,
        })
    }

    async fn reconcile(&mut self) {
        let definitions = match self.services.enabled().await {
            Ok(definitions) => definitions,
            Err(error) => {
                self.retry.schedule();
                tracing::error!(
                    error = error.as_ref() as &(dyn Error + 'static),
                    "could not recover enabled workflow triggers"
                );
                return;
            }
        };
        let removed: Vec<_> = self
            .armed
            .keys()
            .filter(|id| !definitions.contains_key(*id))
            .copied()
            .collect();
        for id in removed {
            self.withdraw(id);
        }
        for (id, definition) in definitions {
            if self.stop.is_cancelled() {
                break;
            }
            let version = definition.version;
            if definition.kind == WorkflowTriggerKind::Schedule
                && schedule::is_off(&definition.node.params)
            {
                self.disable(id, version).await;
                continue;
            }
            match self.arm(definition, true).await {
                Ok(ArmOutcome::Armed(_)) => continue,
                Ok(ArmOutcome::Changed) => {}
                Err(error) => {
                    tracing::error!(
                        %id, error = &error as &(dyn Error + 'static),
                        "a workflow could not rearm"
                    );
                    if matches!(error, HandlerError::Refused(_)) {
                        self.disable(id, version).await;
                        continue;
                    }
                }
            }
            // Do not run stale settings or discard the saved cursor and pending fires.
            self.armed.remove(&id);
            self.retry.schedule();
        }
        self.reschedule();
        if let Err(error) = self.refresh_starts().await {
            tracing::error!(
                error = &error as &(dyn Error + 'static),
                "could not recover workflow starts and pending questions"
            );
        }
    }

    async fn refresh_starts(&mut self) -> Result<(), HandlerError> {
        let result = async {
            self.services.engine.restore_starts().await?;
            self.services.engine.close_unheld_chain_cards().await
        }
        .await;
        if result.is_err() {
            self.retry.schedule();
        }
        result.map_err(HandlerError::Internal)
    }

    async fn disable(&mut self, id: WorkflowDefinitionId, version: WorkflowVersionId) {
        match self.services.disarm(id, version).await {
            Ok(()) => self.withdraw(id),
            Err(error) => {
                self.armed.remove(&id);
                self.retry.schedule();
                tracing::error!(
                    %id, error = &error as &(dyn Error + 'static),
                    "a workflow could not disarm"
                );
            }
        }
    }

    fn withdraw(&mut self, id: WorkflowDefinitionId) {
        let changes = &self.services.engine.definitions.changes_for_clients;
        if let Some(armed) = self.armed.remove(&id)
            && let Some(at) = armed.definition.next
        {
            changes.schedule(
                id,
                &armed.definition.node.id,
                WorkflowScheduleChange::Disarmed,
                at,
                None,
            );
        } else {
            changes.definition(id);
        }
    }

    async fn arm(
        &mut self,
        mut definition: Definition,
        recovering: bool,
    ) -> Result<ArmOutcome, HandlerError> {
        let id = definition.id;
        // A changed version can name new secrets without changing its trigger. Reuse the
        // watcher only after the owner has authorized that version.
        let existing = self
            .armed
            .get_mut(&id)
            .filter(|armed| armed.definition.same_trigger(&definition));
        if !recovering
            || existing
                .as_ref()
                .is_none_or(|armed| armed.definition.version != definition.version)
        {
            let target = self
                .services
                .engine
                .version_target(definition.version)
                .await?;
            let owner = self
                .services
                .machines
                .read_owner()
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?;
            if let PolicyDecision::Deny { errors } = WorkflowAction::Author(target).check(
                &self.services.authorizer,
                owner.as_ref(),
                None,
            ) {
                return Err(unarmable(if errors.is_empty() {
                    "A rule prevents this workflow from arming.".to_owned()
                } else {
                    errors.join(" ")
                }));
            }
        }
        if let Some(armed) = existing {
            if definition.version != armed.definition.version {
                self.events.notify_one();
                self.chains.notify_one();
            }
            armed.definition = definition;
            return Ok(ArmOutcome::Armed(armed.definition.next.clone()));
        }
        let node = &definition.node;
        if node.disabled == Some(true) || node.kind_version.get() != 1 {
            return Err(unarmable("This workflow has no trigger that can arm."));
        }
        let options: delivery::Options = parameters(&node.params).map_err(unarmable)?;
        // A watcher may outlive many fires. Do not retain a claim while it is armed.
        let (existing, placement) = {
            let session = self
                .sessions
                .for_workflow(id, definition.name.clone(), options.project)
                .await?;
            if session.version != definition.version
                || session.placement.provider != definition.provider
            {
                return Ok(ArmOutcome::Changed);
            }
            (
                session.create.is_none().then_some(session.id),
                session.placement,
            )
        };
        let source = match definition.kind {
            WorkflowTriggerKind::Schedule => {
                if schedule::is_off(&node.params) {
                    return Err(unarmable("Set a schedule before enabling this workflow."));
                }
                let clock = schedule::Schedule::read(&node.params).map_err(unarmable)?;
                if let Some(due) = &definition.next {
                    let at = due
                        .timestamp()
                        .ok_or_else(|| unarmable("The saved schedule time is invalid."))?;
                    if at < self.resumed_at {
                        definition.pending_missed_fire = Some(WorkflowMissedFire {
                            scheduled_at: due.clone(),
                            disposition: clock.missed_fire,
                        });
                        if clock.missed_fire == WorkflowMissedFirePolicy::Skip {
                            definition.next =
                                Some(clock.next(at, self.resumed_at).map_err(unarmable)?);
                        }
                    }
                } else {
                    let now = jiff::Timestamp::now();
                    definition.next = Some(clock.next(now, now).map_err(unarmable)?);
                }
                Source::Schedule(clock)
            }
            WorkflowTriggerKind::FileWatch => Source::Files(Box::new(
                files::Watch::start(
                    &definition,
                    self.changes.clone(),
                    &self.services,
                    &placement,
                    recovering,
                )
                .await?,
            )),
            WorkflowTriggerKind::SessionEvent | WorkflowTriggerKind::Error => Source::Events(
                Arc::new(events::Filter::read(&definition).map_err(unarmable)?),
            ),
            WorkflowTriggerKind::Manual
            | WorkflowTriggerKind::Chat
            | WorkflowTriggerKind::Webhook
            | WorkflowTriggerKind::SubWorkflow => Source::Direct,
        };
        let outcome = self
            .services
            .save_arm(&definition, existing)
            .await
            .map_err(HandlerError::Internal)?;
        if matches!(outcome, ArmOutcome::Changed) {
            return Ok(outcome);
        }
        if self.armed.get(&id).is_some_and(|previous| {
            matches!(previous.source, Source::Schedule(_))
                && (!matches!(source, Source::Schedule(_))
                    || previous.definition.node.id != node.id)
        }) {
            self.withdraw(id);
        }
        let changes = &self.services.engine.definitions.changes_for_clients;
        if let Some(at) = &definition.next {
            changes.schedule(
                id,
                &node.id,
                WorkflowScheduleChange::Armed,
                at.clone(),
                Some(at.clone()),
            );
        } else {
            changes.definition(id);
        }
        self.armed.insert(
            id,
            Armed {
                definition,
                sessions: Arc::clone(&self.sessions),
                placement,
                chain_changes: Arc::clone(&self.chains),
                source,
                options,
                retry: false,
            },
        );
        self.events.notify_one();
        self.chains.notify_one();
        Ok(outcome)
    }

    fn reschedule(&mut self) {
        let next = self
            .armed
            .values()
            .filter(|armed| !armed.retry)
            .filter_map(|armed| armed.definition.next.as_ref()?.timestamp())
            .min();
        if self.timer.as_ref().map(|(at, _)| *at) == next {
            return;
        }
        if let Some((_, timer)) = self.timer.take() {
            timer.cancel();
        }
        let Some(next) = next else {
            return;
        };
        let due = Arc::clone(&self.due);
        match self.services.scheduler.schedule_at(
            "workflow schedule",
            JobCondition::Always,
            next.into(),
            move |_| {
                due.notify_one();
                async { Ok(()) }.boxed()
            },
        ) {
            Ok(timer) => self.timer = Some((next, timer)),
            Err(error) => {
                self.retry.schedule();
                tracing::error!(
                    error = &error as &(dyn Error + 'static),
                    "the next workflow schedule could not be set"
                );
            }
        }
    }
}
