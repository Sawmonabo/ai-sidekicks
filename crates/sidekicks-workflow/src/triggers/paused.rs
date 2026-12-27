//! A paused trigger commits the occurrence with its cursor. On release its run and removal
//! commit together. Only the worker changes this part of the queue.

use serde::{Deserialize, Serialize};
use sidekicks_contracts::workflow::definition::builder::WorkflowWebhookFireOutcome;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowVersionId,
};
use sidekicks_contracts::workflow::run::trigger::WorkflowTriggerKind;
use sidekicks_contracts::workflow::subscription::WorkflowScheduleChange;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::stored_column::{optional_text_column, text_column};
use sidekicks_store::database::writer::WriteError;

use super::delivery::Occurrence;
use super::{Armed, TriggerServices, Worker, webhook};
use crate::engine::WorkflowEngine;
use crate::engine::ports::PortError;
use crate::engine::start::WorkflowRunStartError;
use crate::engine::start::hold::PendingStart;

fn key(position: u64) -> String {
    format!("start:{position:020}")
}

fn position(key: String) -> Result<u64, std::num::ParseIntError> {
    key.trim_start_matches("start:").parse()
}

/// A wait keeps the accepted version and original occurrence through restart and rotation.
#[derive(Serialize, Deserialize)]
pub(super) struct QueuedFire<T = Occurrence> {
    version: WorkflowVersionId,
    placement: crate::engine::WorkflowPlacement,
    // Chain ownership queries use the occurrence's top-level chain.
    #[serde(flatten)]
    pub(super) fire: T,
}

impl QueuedFire {
    /// A token rotation alone leaves the saved workflow and its placement intact.
    pub(super) fn matches(&self, armed: &Armed) -> bool {
        self.version == armed.definition.version && self.placement == armed.placement
    }
}

/// A durable occurrence was either settled or still needs its chain decision.
pub(super) enum Release {
    Consumed,
    HeldOnChain,
}

// The same cursor guard runs inside the start event or alone with a refusal.
fn missed_guard(error: &PortError) -> bool {
    let write = match error.downcast_ref::<HandlerError>() {
        Some(HandlerError::Internal(fault)) => {
            match fault.downcast_ref::<WorkflowRunStartError>() {
                Some(WorkflowRunStartError::Append(error)) => error.write_error(),
                _ => None,
            }
        }
        _ => error.downcast_ref::<WriteError>(),
    };
    matches!(write, Some(WriteError::Refused { row_count: 0, .. }))
}

impl Armed {
    /// The overlap slot owns its occurrence. A paused start can serialize it by reference.
    pub(super) fn queued<T>(&self, fire: T) -> QueuedFire<T> {
        QueuedFire {
            version: self.definition.version,
            placement: self.placement.clone(),
            fire,
        }
    }

    /// Records a waiting start without keeping a webhook body or a whole event in memory.
    pub(super) async fn defer(
        &self,
        services: &TriggerServices,
        start: PendingStart,
        fire: &Occurrence,
        mut statements: Vec<WriteStatement>,
    ) -> Result<(), PortError> {
        let value = serde_json::to_string(&self.queued(fire))?;
        statements.push(self.definition.state(&key(start.position), &value));
        services.writer.write(statements).await?;
        start.stored();
        Ok(())
    }

    /// Only the latest overlap wait survives. It can join the machine hold once its
    /// predecessor finishes, keeping its original time and any newer trigger cursor.
    pub(super) async fn release_wait(
        &mut self,
        services: &TriggerServices,
    ) -> Result<(), PortError> {
        let Some(queued) = &self.definition.waiting else {
            return Ok(());
        };
        if services.running(self.definition.id).await?.is_some() {
            return Ok(());
        }
        let pause = services.engine.starts.pending(None);
        match self.release(services, queued, "waiting", pause).await? {
            Release::Consumed => self.definition.waiting = None,
            Release::HeldOnChain => {
                return Err("an independent trigger needed chain approval".into());
            }
        }
        Ok(())
    }

    /// Resume only the saved version and place, under the current start policy.
    pub(super) async fn release(
        &self,
        services: &TriggerServices,
        queued: &QueuedFire,
        key: &str,
        pause: Option<PendingStart>,
    ) -> Result<Release, PortError> {
        let definition = &self.definition;
        let last = definition
            .last
            .as_ref()
            .ok_or("A waiting trigger lost its last fire.")?;
        let fire = &queued.fire;
        let webhook = definition.kind == WorkflowTriggerKind::Webhook;
        let consume = |outcome| {
            let mut statements = vec![
                definition.advance(last, definition.next.as_ref(), None),
                definition.clear_state(key),
            ];
            if webhook && let Some(outcome) = outcome {
                statements.push(webhook::settle_waiting(
                    definition.id,
                    Some(&fire.at),
                    outcome,
                ));
            }
            statements
        };
        let changes = &services.engine.definitions.changes_for_clients;
        if queued.matches(self) {
            if let Some(start) = pause {
                self.defer(services, start, fire, consume(None)).await?;
                return Ok(Release::Consumed);
            }
            let statements = consume(Some(WorkflowWebhookFireOutcome::Started));
            match self.submit(services, fire, statements, None).await {
                Ok(Some(_)) => {
                    if self.schedule.is_some() {
                        changes.schedule(
                            definition.id,
                            &definition.node.id,
                            WorkflowScheduleChange::Fired,
                            fire.at.clone(),
                            definition.next.clone(),
                        );
                    } else if webhook {
                        changes.webhook(Some(definition.id));
                    }
                    return Ok(Release::Consumed);
                }
                Ok(None) => return Ok(Release::HeldOnChain),
                Err(error) => {
                    // Database faults and shutdown leave the occurrence queued for retry.
                    match error.downcast_ref::<HandlerError>() {
                        Some(HandlerError::Refused(_)) => {}
                        Some(HandlerError::Internal(fault))
                            if matches!(
                                fault.downcast_ref::<WorkflowRunStartError>(),
                                Some(WorkflowRunStartError::ChainRootMissing { .. })
                            ) => {}
                        _ => return Err(error),
                    }
                    tracing::error!(%error,id=%definition.id,"a waiting workflow start was refused");
                }
            }
        }
        services
            .writer
            .write(consume(Some(WorkflowWebhookFireOutcome::Refused)))
            .await?;
        if webhook {
            changes.webhook(Some(definition.id));
        }
        Ok(Release::Consumed)
    }
}

struct WaitingFire {
    id: WorkflowDefinitionId,
    queued: QueuedFire,
    next: Option<u64>,
}

impl TriggerServices {
    async fn waiting_fire(&self, number: u64) -> Result<Option<WaitingFire>, PortError> {
        use rusqlite::OptionalExtension as _;
        self.pool
            .read(ReadLength::Short, move |reader| {
                let mut statement = reader.prepare_cached(
                    "SELECT definition_id,value_json,
                    (SELECT key FROM workflow_node_state WHERE node_id<>'' AND key GLOB 'start:*'
                        AND key>?1 ORDER BY key LIMIT 1)
                 FROM workflow_node_state WHERE node_id<>'' AND key GLOB 'start:*' AND key=?1",
                )?;
                Ok::<_, PortError>(
                    statement
                        .query_row([key(number)], |row| {
                            Ok(WaitingFire {
                                id: text_column(row, 0, |id| WorkflowDefinitionId::new(&id))?,
                                queued: text_column(row, 1, |text| serde_json::from_str(&text))?,
                                next: optional_text_column(row, 2, position)?,
                            })
                        })
                        .optional()?,
                )
            })
            .await
    }
}

impl WorkflowEngine {
    /// Restores the trigger queue before other starts can enter and after triggers change.
    /// A read failure leaves the queue untouched.
    pub async fn restore_starts(&self) -> Result<(), PortError> {
        let (count, first, last) = self
            .reloader
            .pool
            .read(ReadLength::Short, |reader| {
                let mut statement = reader.prepare_cached(
                    "SELECT count(*),min(key),max(key) FROM workflow_node_state
                    WHERE node_id<>'' AND key GLOB 'start:*'",
                )?;
                Ok::<_, PortError>(statement.query_row([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        optional_text_column(row, 1, position)?,
                        optional_text_column(row, 2, position)?,
                    ))
                })?)
            })
            .await?;
        self.starts.restore(usize::try_from(count)?, first, last);
        Ok(())
    }
}

impl Worker {
    /// Replays one occurrence, allowing commands and a second pause between releases.
    pub(super) async fn release_start(&mut self, number: u64) -> Result<(), PortError> {
        let services = &self.services;
        let Some(waiting) = services.waiting_fire(number).await? else {
            return services.engine.restore_starts().await;
        };
        let Some(armed) = self.armed.get_mut(&waiting.id) else {
            return Err("A paused workflow trigger was not rearmed.".into());
        };
        let Some(_turn) = services.engine.starts.release_fire(number) else {
            return Ok(());
        };
        let key = key(number);
        match armed.release(services, &waiting.queued, &key, None).await {
            Ok(Release::Consumed) => services.engine.starts.consumed(waiting.next),
            Ok(Release::HeldOnChain) => {
                // An approval can put this fire back in the queue before the gate opens.
                armed
                    .hold(services, &waiting.queued.fire, Some(&key))
                    .await?;
                services.engine.restore_starts().await?;
            }
            Err(error)
                if armed.definition.kind == WorkflowTriggerKind::Webhook
                    && missed_guard(&error) =>
            {
                // A concurrent save can invalidate the start before its commit. Reload the
                // arm and queue so the next turn refuses that version without pausing everyone.
                let version = armed.definition.version;
                self.reconcile().await;
                if self
                    .armed
                    .get(&waiting.id)
                    .is_some_and(|current| current.definition.version == version)
                {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }
}
