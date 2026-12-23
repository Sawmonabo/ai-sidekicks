//! All unattended starts pass through the engine's normal admission and policy checks.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::wire::AnyValue;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_contracts::workflow::definition::events::WorkflowTriggerFiredPayload;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::definition::methods::WorkflowWebhookFireOutcome;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::trigger::{
    WorkflowRunChainPlace, WorkflowRunMode, WorkflowStartedBy, WorkflowTriggerKind,
};
use sidekicks_store::events::session::appender::SessionEventDraft;

use super::{Armed, FireReceipt, TriggerServices, Worker, WorkflowScheduleChange, webhook};
use crate::engine::ports::PortError;
use crate::engine::start::{WorkflowRunStart, WorkflowStartArrival};

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
/// Settings that affect how an occurrence starts its run.
pub(super) struct Options {
    project: Option<ProjectId>,
    overlap: Overlap,
    respond: Response,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Overlap {
    #[default]
    Skip,
    Wait,
    Alongside,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Response {
    #[default]
    Immediate,
    OnFinish,
}

impl Options {
    /// Reads the selected repository and delivery policies before switching on.
    pub(super) fn read(params: &JsonRecord) -> Result<Self, String> {
        super::parameters(params)
    }
}

#[derive(Serialize, Deserialize)]
/// One source occurrence, kept verbatim while a chain waits for approval.
pub(super) struct Occurrence {
    pub(super) at: WireInstant,
    pub(super) input: Value,
    pub(super) started_by: WorkflowStartedBy,
    pub(super) chain: WorkflowRunChainPlace,
    pub(super) event: Option<i64>,
}

impl Occurrence {
    /// Starts an independent chain unless the source identifies a parent.
    pub(super) fn new(at: WireInstant, input: Value, started_by: WorkflowStartedBy) -> Self {
        Self {
            at,
            input,
            started_by,
            chain: WorkflowRunChainPlace::Starts {},
            event: None,
        }
    }
}

/// What a webhook can acknowledge once the delivery commits.
pub(super) enum Delivery {
    Started(WorkflowRunId),
    Finish(WorkflowRunId),
    Waiting,
    Skipped,
}

impl Armed {
    /// Consumes a fire according to its overlap policy or releases a collapsed wait.
    pub(super) async fn deliver(
        &mut self,
        services: &TriggerServices,
        mut fire: Occurrence,
        release: bool,
    ) -> Result<Delivery, PortError> {
        let definition = &self.definition;
        let id = definition.id;
        let webhook = definition.kind == WorkflowTriggerKind::Webhook;
        let overlap = (webhook || self.schedule.is_some())
            && !matches!(self.options.overlap, Overlap::Alongside);
        // A pause queues each new fire before overlap can skip or collapse it. A previous
        // overlap wait still has to clear its own running predecessor before it can join.
        let mut paused = if release {
            None
        } else {
            services.engine.starts.pending(None)
        };
        let running = if overlap && paused.is_none() {
            services.running(id).await?
        } else {
            None
        };
        if release {
            if running.is_some() {
                return Ok(Delivery::Waiting);
            }
            paused = services.engine.starts.pending(None);
        }

        // Multiple events can share a millisecond. The row's compare-and-swap and the log cursor
        // protect replay, and the next representable instant distinguishes their fired events.
        if let Some(previous) = &definition.last
            && fire.at.as_str() <= previous.as_str()
            && (!release || self.schedule.is_none())
        {
            let last = previous
                .timestamp()
                .ok_or("stored workflow fire time is invalid")?;
            fire.at =
                WireInstant::from_timestamp(last.checked_add(std::time::Duration::from_millis(1))?)
                    .ok_or("fire time overflow")?;
        }
        let next = if release {
            definition.next.clone()
        } else if let Some(schedule) = &self.schedule {
            Some(
                schedule.next(
                    fire.at
                        .timestamp()
                        .ok_or("a schedule has an invalid time")?,
                    Timestamp::now(),
                )?,
            )
        } else {
            None
        };
        // Releasing an older overlap wait must preserve any newer paused schedule cursor.
        let last = if release && self.schedule.is_some() {
            definition
                .last
                .clone()
                .ok_or("A waiting schedule lost its last fire.")?
        } else {
            fire.at.clone()
        };
        let wait = matches!(self.options.overlap, Overlap::Wait);
        let mut statements =
            vec![definition.advance(&last, next.as_ref(), running.as_ref().filter(|_| !wait))];
        if let Some(row) = fire.event {
            statements.push(definition.state("event", &row.to_string()));
        }
        if release {
            statements.push(definition.clear_state("waiting"));
        }
        let outcome = match (running.is_some(), wait) {
            (false, _) if paused.is_some() => WorkflowWebhookFireOutcome::Waiting,
            (true, true) => WorkflowWebhookFireOutcome::Waiting,
            (true, false) => WorkflowWebhookFireOutcome::Skipped,
            (false, _) => WorkflowWebhookFireOutcome::Started,
        };
        if webhook && !release {
            statements.push(webhook::record(id, outcome));
        }
        let delivery = if let Some(pending) = paused {
            self.defer(services, pending, &fire, statements).await?;
            if release {
                self.definition.waiting = None;
            }
            Delivery::Waiting
        } else if running.is_some() {
            let pending = if wait {
                let pending = json!({"at":fire.at,"input":fire.input});
                statements.push(definition.state("waiting", &serde_json::to_string(&pending)?));
                Some(pending)
            } else {
                None
            };
            services.writer.write(statements).await?;
            self.definition.waiting = pending;
            if wait {
                Delivery::Waiting
            } else {
                Delivery::Skipped
            }
        } else {
            let Some(run) = self.submit(services, &fire, statements).await? else {
                self.hold(services, &fire, None).await?;
                return Ok(Delivery::Waiting);
            };
            if release {
                self.definition.waiting = None;
            }
            if webhook && matches!(self.options.respond, Response::OnFinish) {
                Delivery::Finish(run)
            } else {
                Delivery::Started(run)
            }
        };
        if let Some(upcoming) = &next {
            let (event, at) = match delivery {
                Delivery::Waiting => (WorkflowScheduleChange::Armed, upcoming),
                Delivery::Skipped => (WorkflowScheduleChange::Skipped, &fire.at),
                Delivery::Started(_) | Delivery::Finish(_) => {
                    (WorkflowScheduleChange::Fired, &fire.at)
                }
            };
            services.engine.definitions.changes_for_clients.schedule(
                id,
                &self.definition.node.id,
                event,
                at.clone(),
                next.clone(),
            );
        }
        self.definition.last = Some(last);
        self.definition.next = next;
        if let Some(row) = fire.event {
            self.definition.cursor = row;
        }
        Ok(delivery)
    }

    /// Passes the event and state changes to the engine for the run’s transaction.
    pub(super) async fn submit(
        &self,
        services: &TriggerServices,
        fire: &Occurrence,
        statements: Vec<sidekicks_store::database::statement::WriteStatement>,
    ) -> Result<Option<WorkflowRunId>, PortError> {
        let definition = &self.definition;
        let id = definition.id;
        let webhook = definition.kind == WorkflowTriggerKind::Webhook;
        let payload = WorkflowTriggerFiredPayload {
            session_id: self.session,
            definition_id: id,
            node_id: definition.node.id.clone(),
            scheduled_instant: fire.at.clone(),
        };
        let event = if self.schedule.is_some() {
            SessionEvent::WorkflowScheduleFired(payload)
        } else {
            SessionEvent::WorkflowTriggerFired(payload)
        };
        let start = WorkflowRunStart {
            receipt: None,
            workflow_version_id: definition.version,
            session_id: self.session,
            project_id: self.options.project,
            mode: if webhook {
                WorkflowRunMode::Webhook
            } else {
                WorkflowRunMode::Trigger
            },
            trigger_kind: definition.kind,
            arrival: WorkflowStartArrival::Trigger,
            started_by: fire.started_by.clone(),
            parent_step: None,
            chain: fire.chain.clone(),
            input: Some(vec![WorkflowItem {
                json: AnyValue(fire.input.clone()),
                binary: None,
                paired_item: None,
                error: None,
            }]),
        };
        let receipt = FireReceipt {
            event: SessionEventDraft::of_session(self.session, &event)?,
            statements,
        };
        Ok(services.engine.fire(start, receipt).await?)
    }

    /// Starts the most recent pending fire once no run of this workflow remains active.
    pub(super) async fn release_wait(
        &mut self,
        services: &TriggerServices,
    ) -> Result<(), PortError> {
        if let Some(pending) = &self.definition.waiting {
            let at = serde_json::from_value(pending["at"].clone())?;
            let by = if self.schedule.is_some() {
                WorkflowStartedBy::Schedule {}
            } else {
                WorkflowStartedBy::Webhook {}
            };
            self.deliver(
                services,
                Occurrence::new(at, pending["input"].clone(), by),
                true,
            )
            .await?;
        }
        Ok(())
    }
}

impl Worker {
    /// Advances due schedules and arms one timer for the earliest next occurrence.
    pub(super) async fn schedules(&mut self) {
        let now = Timestamp::now();
        let mut due: Vec<_> = self
            .armed
            .values_mut()
            .filter_map(|armed| {
                let at = armed.definition.next.as_ref()?;
                let instant = at.timestamp()?;
                if instant > now {
                    return None;
                }
                Some((instant, at.clone(), armed))
            })
            .collect();
        due.sort_unstable_by_key(|(instant, _, armed)| (*instant, armed.definition.id));
        for (instant, at, armed) in due {
            if self.stop.is_cancelled() {
                break;
            }
            let id = armed.definition.id;
            let input = json!({"scheduledInstant":at});
            if let Err(error) = armed
                .deliver(
                    &self.services,
                    Occurrence::new(at.clone(), input, WorkflowStartedBy::Schedule {}),
                    false,
                )
                .await
            {
                tracing::error!(%error,%id,"a scheduled workflow could not start");
                // A denied start must not spin on the already-due timer.
                let clock = armed
                    .schedule
                    .as_ref()
                    .expect("only schedules store a next fire");
                let next = match clock.next(instant, now) {
                    Ok(next) => Some(next),
                    Err(error) => {
                        tracing::error!(%error,%id,"the schedule has no next fire");
                        None
                    }
                };
                let advance = armed.definition.advance(&at, next.as_ref(), None);
                match self.services.writer.write(vec![advance]).await {
                    Ok(_) => {
                        if let Some(upcoming) = &next {
                            self.services
                                .engine
                                .definitions
                                .changes_for_clients
                                .schedule(
                                    id,
                                    &armed.definition.node.id,
                                    WorkflowScheduleChange::Armed,
                                    upcoming.clone(),
                                    next.clone(),
                                );
                        }
                        armed.definition.next = next;
                        armed.definition.last = Some(at);
                    }
                    Err(error) => {
                        tracing::error!(%error,%id,"the next schedule could not be saved");
                        armed.definition.next = None;
                    }
                }
            }
        }
        self.reschedule();
    }
}
