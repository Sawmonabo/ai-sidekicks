//! All unattended starts pass through the engine's normal admission and policy checks.

use std::error::Error;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::wire::AnyValue;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::definition::builder::WorkflowWebhookFireOutcome;
use sidekicks_contracts::workflow::definition::events::WorkflowTriggerFiredPayload;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::trigger::{
    WorkflowMissedFire, WorkflowRunChainPlace, WorkflowRunMode, WorkflowStartedBy,
    WorkflowTriggerKind,
};
use sidekicks_store::events::session::appender::SessionEventDraft;

use super::{Armed, FireReceipt, Source, TriggerServices, Worker, WorkflowScheduleChange, webhook};
use crate::engine::ports::PortError;
use crate::engine::start::{WorkflowRunStart, WorkflowStartArrival, mint_run_id};

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
/// Settings that affect how an occurrence starts its run.
pub(super) struct Options {
    pub(super) project: Option<ProjectId>,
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
    /// Only direct webhook starts can wait for their run to finish.
    pub(super) fn on_finish(&self) -> bool {
        matches!(self.respond, Response::OnFinish)
    }

    fn started(&self, run: WorkflowRunId) -> Delivery {
        if self.on_finish() {
            Delivery::Finish(run)
        } else {
            Delivery::Started(run)
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
/// One source occurrence, kept verbatim while a chain waits for approval.
pub(super) struct Occurrence {
    pub(super) at: WireInstant,
    pub(super) input: Value,
    pub(super) started_by: WorkflowStartedBy,
    pub(super) chain: WorkflowRunChainPlace,
    pub(super) event: Option<i64>,
    pub(super) missed_fire: Option<WorkflowMissedFire>,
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
            missed_fire: None,
        }
    }
}

/// What a webhook can acknowledge once the delivery commits.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Delivery {
    Started(WorkflowRunId),
    Finish(WorkflowRunId),
    Waiting,
    Skipped,
}

impl Armed {
    /// Consumes a new fire according to the machine hold and its own overlap policy.
    pub(super) async fn deliver(
        &mut self,
        services: &TriggerServices,
        mut fire: Occurrence,
        request: Option<&webhook::Receipt>,
    ) -> Result<Delivery, PortError> {
        let definition = &self.definition;
        let id = definition.id;
        let webhook = definition.kind == WorkflowTriggerKind::Webhook;
        let overlap = (webhook || matches!(self.source, Source::Schedule(_)))
            && !matches!(self.options.overlap, Overlap::Alongside);
        // A pause queues each new fire before overlap can skip or collapse it.
        let paused = services.engine.starts.pending(None);
        let running = if overlap && paused.is_none() {
            services.running(id).await?
        } else {
            None
        };

        // Multiple events can share a millisecond. The row's compare-and-swap and the log cursor
        // protect replay, and the next representable instant distinguishes their fired events.
        if let Some(previous) = &definition.last
            && fire.at.as_str() <= previous.as_str()
        {
            let last = previous
                .timestamp()
                .ok_or("stored workflow fire time is invalid")?;
            fire.at =
                WireInstant::from_timestamp(last.checked_add(std::time::Duration::from_millis(1))?)
                    .ok_or("fire time overflow")?;
        }
        let next = if let Source::Schedule(schedule) = &self.source {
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
        let last = fire.at.clone();
        let event = fire.event;
        // A matched file batch has no upstream cursor to replay on restart. Commit
        // it before attempting a start. The watch retains later changes separately.
        let batch = matches!(self.source, Source::Files(_));
        let wait = batch || matches!(self.options.overlap, Overlap::Wait);
        let mut statements =
            vec![definition.advance(&last, next.as_ref(), running.as_ref().filter(|_| !wait))];
        if let Some(row) = event {
            statements.push(definition.state("event", &row.to_string()));
        }
        let outcome = match (running.is_some(), wait) {
            (false, _) if paused.is_some() => WorkflowWebhookFireOutcome::Waiting,
            (true, true) => WorkflowWebhookFireOutcome::Waiting,
            (true, false) => WorkflowWebhookFireOutcome::Skipped,
            (false, _) => WorkflowWebhookFireOutcome::Started,
        };
        if webhook {
            statements.push(webhook::record(id, definition.version, &last, outcome));
        }
        if let Some(request) = request
            && (paused.is_some() || running.is_some())
        {
            let response = if outcome == WorkflowWebhookFireOutcome::Waiting {
                Delivery::Waiting
            } else {
                Delivery::Skipped
            };
            statements.push(request.statement(id, definition.version, &last, &response)?);
        }
        let delivery = if let Some(pending) = paused {
            self.defer(services, pending, &fire, statements).await?;
            Delivery::Waiting
        } else if running.is_some() || batch {
            let pending = if wait {
                let pending = self.queued(fire);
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
                if webhook {
                    services
                        .engine
                        .definitions
                        .changes_for_clients
                        .definition(id);
                }
                Delivery::Skipped
            }
        } else if let Some(run) = self.submit(services, &fire, statements, request).await? {
            self.options.started(run)
        } else {
            self.hold(services, &fire, None).await?;
            Delivery::Waiting
        };
        if let Some(upcoming) = &next {
            let (event, at) = match delivery {
                Delivery::Waiting => (WorkflowScheduleChange::Armed, upcoming),
                Delivery::Skipped => (WorkflowScheduleChange::Skipped, &last),
                Delivery::Started(_) | Delivery::Finish(_) => {
                    (WorkflowScheduleChange::Fired, &last)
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
        if let Some(row) = event {
            self.definition.cursor = row;
        }
        Ok(delivery)
    }

    /// Passes the event and state changes to the engine for the run’s transaction.
    pub(super) async fn submit(
        &self,
        services: &TriggerServices,
        fire: &Occurrence,
        mut statements: Vec<sidekicks_store::database::statement::WriteStatement>,
        request: Option<&webhook::Receipt>,
    ) -> Result<Option<WorkflowRunId>, PortError> {
        let definition = &self.definition;
        let id = definition.id;
        let webhook = definition.kind == WorkflowTriggerKind::Webhook;
        let session = self
            .sessions
            .for_workflow(id, definition.name.clone(), self.options.project)
            .await?;
        let payload = WorkflowTriggerFiredPayload {
            session_id: session.id,
            definition_id: id,
            node_id: definition.node.id.clone(),
            scheduled_instant: fire.at.clone(),
        };
        let event = if matches!(self.source, Source::Schedule(_)) {
            SessionEvent::WorkflowScheduleFired(payload)
        } else {
            SessionEvent::WorkflowTriggerFired(payload)
        };
        let start = WorkflowRunStart {
            receipt: None,
            workflow_version_id: definition.version,
            session_id: session.id,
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
        let run_id = mint_run_id();
        if let Some(request) = request {
            statements.push(request.statement(
                id,
                definition.version,
                &fire.at,
                &self.options.started(run_id),
            )?);
        }
        let receipt = FireReceipt {
            missed_fire: fire.missed_fire.clone(),
            run_id,
            event: SessionEventDraft::of_session(session.id, &event)?,
            statements,
        };
        Ok(services
            .engine
            .fire(start, receipt, session, &self.placement)
            .await?)
    }
}

impl Worker {
    /// Advances due schedules and arms one timer for the earliest next occurrence.
    pub(super) async fn schedules(&mut self) {
        let now = Timestamp::now();
        let mut due: Vec<_> = self
            .armed
            .values_mut()
            .filter(|armed| !armed.retry)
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
            let mut fire = Occurrence::new(at.clone(), input, WorkflowStartedBy::Schedule {});
            // Only the first delivery after recovery carries the decision. The guarded
            // advance moves last even for a pause, an overlap or a final refusal.
            let definition = &armed.definition;
            fire.missed_fire = definition
                .last_missed_fire
                .as_ref()
                .filter(|missed| {
                    definition
                        .last
                        .as_ref()
                        .is_none_or(|last| last.as_str() < missed.scheduled_at.as_str())
                })
                .cloned();
            if let Err(error) = armed.deliver(&self.services, fire, None).await {
                tracing::error!(error = error.as_ref() as &(dyn Error + 'static), %id, "a scheduled workflow could not start");
                if !super::paused::refused(&error) {
                    armed.retry = true;
                    self.retry.schedule();
                    continue;
                }
                // A denied start must not spin on the already-due timer.
                let Source::Schedule(clock) = &armed.source else {
                    unreachable!("only schedules store a next fire");
                };
                let next = match clock.next(instant, now) {
                    Ok(next) => Some(next),
                    Err(error) => {
                        tracing::error!(reason = %error, %id, "the schedule has no next fire");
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
                        tracing::error!(error = &error as &(dyn Error + 'static), %id, "the next schedule could not be saved");
                        armed.retry = true;
                        self.retry.schedule();
                    }
                }
            }
        }
        self.reschedule();
    }
}
