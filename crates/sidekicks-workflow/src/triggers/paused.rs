//! A paused trigger commits the occurrence with its cursor. On release its run and removal
//! commit together. Only the worker changes this part of the queue.

use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::subscription::WorkflowScheduleChange;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::stored_column::{optional_text_column, text_column};

use super::delivery::Occurrence;
use super::{Armed, TriggerServices, Worker};
use crate::engine::ports::PortError;
use crate::engine::start::hold::PendingStart;

fn key(position: u64) -> String {
    format!("start:{position:020}")
}

fn position(key: String) -> Result<u64, std::num::ParseIntError> {
    key.trim_start_matches("start:").parse()
}

impl Armed {
    /// Records a waiting start without keeping a webhook body or a whole event in memory.
    pub(super) async fn defer(
        &self,
        services: &TriggerServices,
        start: PendingStart,
        fire: &Occurrence,
        mut statements: Vec<WriteStatement>,
    ) -> Result<(), PortError> {
        statements.push(
            self.definition
                .state(&key(start.position), &serde_json::to_string(fire)?),
        );
        services.writer.write(statements).await?;
        start.stored();
        Ok(())
    }
}

struct WaitingFire {
    id: WorkflowDefinitionId,
    occurrence: Occurrence,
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
                                occurrence: text_column(row, 1, |text| {
                                    serde_json::from_str(&text)
                                })?,
                                next: optional_text_column(row, 2, position)?,
                            })
                        })
                        .optional()?,
                )
            })
            .await
    }
}

impl Worker {
    /// Rebuilds the count and endpoints after recovery and changes that may withdraw triggers.
    pub(super) async fn refresh_starts(&self) -> Result<(), PortError> {
        let (count, first, last) = self
            .services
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
        self.services
            .engine
            .starts
            .restore(usize::try_from(count)?, first, last);
        Ok(())
    }

    /// Replays one occurrence, allowing commands and a second pause between releases.
    pub(super) async fn release_start(&mut self, number: u64) -> Result<(), PortError> {
        let services = &self.services;
        let Some(waiting) = services.waiting_fire(number).await? else {
            return self.refresh_starts().await;
        };
        let Some(armed) = self.armed.get_mut(&waiting.id) else {
            return Err("A paused workflow trigger was not rearmed.".into());
        };
        let Some(_turn) = services.engine.starts.release_fire(number) else {
            return Ok(());
        };
        let fire = waiting.occurrence;
        let key = key(number);
        let definition = &armed.definition;
        let last = definition
            .last
            .as_ref()
            .ok_or("A paused trigger lost its last fire.")?;
        let guard = definition.advance(last, definition.next.as_ref(), None);
        let clear = definition.clear_state(&key);
        match armed.submit(services, &fire, vec![guard, clear]).await {
            Ok(Some(_)) => {
                if armed.schedule.is_some() {
                    services.engine.definitions.changes_for_clients.schedule(
                        definition.id,
                        &definition.node.id,
                        WorkflowScheduleChange::Fired,
                        fire.at,
                        definition.next.clone(),
                    );
                }
            }
            Ok(None) => {
                // An approval can arrive while the gate opens and put this fire at the
                // back of the line. Read the new head before releasing the next start.
                armed.hold(services, &fire, Some(&key)).await?;
                return self.refresh_starts().await;
            }
            Err(error) => {
                // A policy refusal ends this occurrence. A database fault or shutdown
                // leaves it queued for the next release.
                if !matches!(
                    error.downcast_ref::<HandlerError>(),
                    Some(HandlerError::Refused(_))
                ) {
                    return Err(error);
                }
                let guard = definition.advance(last, definition.next.as_ref(), None);
                services
                    .writer
                    .write(vec![guard, definition.clear_state(&key)])
                    .await?;
                tracing::error!(%error,id=%definition.id,"a paused workflow start was refused");
            }
        }
        services.engine.starts.consumed(waiting.next);
        Ok(())
    }
}
