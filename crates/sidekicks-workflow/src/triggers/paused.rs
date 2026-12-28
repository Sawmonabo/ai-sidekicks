//! A paused trigger commits the occurrence with its cursor. On release its run and removal
//! commit together. Only the worker changes this part of the queue.

use std::error::Error;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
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

use super::delivery::Occurrence;
use super::{Armed, Source, TriggerServices, Worker, webhook};
use crate::engine::WorkflowEngine;
use crate::engine::ports::PortError;
use crate::engine::start::WorkflowRunStartError;
use crate::engine::start::hold::PendingStart;

fn key(position: u64) -> String {
    format!("start:{position:020}")
}

fn position(key: &str) -> Result<u64, std::num::ParseIntError> {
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

/// Both queues retain a joined chain's root. Only a chain hold can open its question.
pub(crate) enum QueuedStarts {
    /// The chain counter stopped this start.
    Held,
    /// The machine is paused or the trigger has a waiting occurrence.
    Deferred,
}

impl QueuedStarts {
    /// The same key predicate selects each queue and its partial index.
    pub(crate) fn keys(&self) -> &'static str {
        match self {
            Self::Held => "key GLOB 'chain:*'",
            Self::Deferred => "(key GLOB 'start:*' OR key = 'waiting')",
        }
    }

    /// A queued occurrence retains its original chain across pause, restart and release.
    pub(crate) fn for_chain(&self, root: &str) -> String {
        format!(
            "EXISTS (SELECT 1 FROM workflow_node_state AS held
               JOIN workflow_triggers AS trigger ON trigger.definition_id = held.definition_id
                AND trigger.node_id = held.node_id AND trigger.enabled = 1
              WHERE held.node_id <> '' AND {}
                AND json_extract(held.value_json, '$.chain.chainRootRunId') = {root})",
            self.keys()
        )
    }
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

/// Advance past a final refusal only. Storage, shutdown and unavailable workspace
/// errors leave the occurrence at its durable cursor for another attempt.
pub(super) fn refused(error: &PortError) -> bool {
    match error.downcast_ref::<HandlerError>() {
        Some(HandlerError::Refused(reason)) => !matches!(
            reason.code,
            RefusalCode::WorkspaceExecutionRootUnresolved
                | RefusalCode::WorkspacePreparationFailed
                | RefusalCode::WorkspaceRootUnavailable
        ),
        Some(HandlerError::Internal(fault)) => matches!(
            fault.downcast_ref::<WorkflowRunStartError>(),
            Some(WorkflowRunStartError::ChainRootMissing { .. })
        ),
        _ => false,
    }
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
        if self.definition.waiting.is_none() {
            self.stage_files(services).await?;
        }
        let Some(queued) = &self.definition.waiting else {
            return Ok(());
        };
        if !matches!(self.source, Source::Files(_))
            && services.running(self.definition.id).await?.is_some()
        {
            return Ok(());
        }
        let pause = services.engine.starts.pending(None);
        match self.release(services, queued, "waiting", pause).await? {
            Release::Consumed => {}
            Release::HeldOnChain => self.hold(services, &queued.fire, Some("waiting")).await?,
        }
        self.definition.waiting = None;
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
                    if matches!(self.source, Source::Schedule(_)) {
                        changes.schedule(
                            definition.id,
                            &definition.node.id,
                            WorkflowScheduleChange::Fired,
                            &fire.at,
                            definition.next.as_ref(),
                        );
                    } else if webhook {
                        changes.webhook(Some(definition.id));
                    }
                    return Ok(Release::Consumed);
                }
                Ok(None) => return Ok(Release::HeldOnChain),
                Err(error) => {
                    if !refused(&error) {
                        return Err(error);
                    }
                    tracing::error!(error = error.as_ref() as &(dyn Error + 'static), id = %definition.id, "a waiting workflow start was refused");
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
                                next: optional_text_column(row, 2, |key| position(&key))?,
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
                        optional_text_column(row, 1, |key| position(&key))?,
                        optional_text_column(row, 2, |key| position(&key))?,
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
        match armed.release(services, &waiting.queued, &key, None).await? {
            Release::Consumed => services.engine.starts.consumed(waiting.next),
            Release::HeldOnChain => {
                // An approval can put this fire back in the queue before the gate opens.
                armed
                    .hold(services, &waiting.queued.fire, Some(&key))
                    .await?;
                services.engine.restore_starts().await?;
            }
        }
        Ok(())
    }
}
