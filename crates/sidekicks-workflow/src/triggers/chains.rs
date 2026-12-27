//! A fire waiting on its chain is durable, but it creates no run until the person agrees.
//! The answer and a replay after startup both read the same recorded gate decision.

use std::collections::HashSet;
use std::error::Error;

use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::trigger::WorkflowRunChainPlace;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::text_column;

use super::paused::{QueuedFire, Release};
use super::{Armed, Worker, delivery::Occurrence};
use crate::engine::ports::PortError;
use crate::triggers::TriggerServices;

struct HeldFire {
    id: WorkflowDefinitionId,
    key: String,
    root: WorkflowRunId,
    keep: Option<bool>,
    queued: QueuedFire,
}

impl Armed {
    /// Saves the fire before opening the question, so a fast answer cannot race past it.
    pub(super) async fn hold(
        &self,
        services: &TriggerServices,
        fire: &Occurrence,
        deferred_key: Option<&str>,
    ) -> Result<(), PortError> {
        let WorkflowRunChainPlace::Joins { .. } = fire.chain else {
            return Err("a chain held its own first run".into());
        };
        let key = format!("chain:{}", mint_uuid_v7());
        let mut statements = vec![
            self.definition
                .state(&key, &serde_json::to_string(&self.queued(fire))?),
        ];
        if let Some(paused) = deferred_key {
            // The cursor was already advanced. A later occurrence may now be the latest.
            statements.push(self.definition.clear_state(paused));
        } else {
            statements.push(self.definition.advance(&fire.at, None, None));
            if let Some(row) = fire.event {
                statements.push(self.definition.state("event", &row.to_string()));
            }
        }
        services.writer.write(statements).await?;
        // One read handles both a new question and an answer that raced this write.
        // The occurrence is already durable, even if the card cannot open immediately.
        self.chain_changes.notify_one();
        Ok(())
    }

    async fn resolve(&self, services: &TriggerServices, held: HeldFire) -> Result<(), PortError> {
        match held.keep {
            None => services.engine.hold_trigger(held.root).await?,
            Some(false) => {
                services
                    .writer
                    .write(vec![self.definition.clear_state(&held.key)])
                    .await?;
            }
            Some(true) => {
                let pause = services.engine.starts.pending(None);
                if matches!(
                    self.release(services, &held.queued, &held.key, pause)
                        .await?,
                    Release::HeldOnChain
                ) {
                    return Err("an approved chain was held again".into());
                }
            }
        }
        Ok(())
    }
}

impl Worker {
    /// Reconciles the held fires against decisions already in the database.
    pub(super) async fn resume_chains(&mut self) {
        if let Err(error) = self.read_answers().await {
            tracing::error!(
                error = error.as_ref() as &(dyn Error + 'static),
                "held workflow triggers could not read their answers"
            );
            self.retry.chains = true;
            self.retry.schedule();
        }
    }

    async fn read_answers(&mut self) -> Result<(), PortError> {
        let mut asked = HashSet::new();
        let mut cursor = String::new();
        loop {
            let page = self
                .services
                .pool
                .read(ReadLength::Short, move |connection| {
                    let mut statement = connection.prepare_cached(
                        "SELECT held.definition_id,held.key,
                        json_extract(held.value_json,'$.chain.chainRootRunId'),
                        CASE WHEN root.id IS NULL THEN 0
                            WHEN root.chain_kept_going=1 THEN 1
                            WHEN EXISTS (SELECT 1 FROM workflow_gate_resolutions
                                WHERE workflow_run_id=root.id AND node_id IS NULL) THEN 0 END,
                        held.value_json
                    FROM workflow_node_state held
                    JOIN workflow_triggers t ON t.definition_id=held.definition_id
                       AND t.node_id=held.node_id AND t.enabled=1
                    LEFT JOIN workflow_runs root
                       ON root.id=json_extract(held.value_json,'$.chain.chainRootRunId')
                    WHERE held.node_id<>'' AND held.key GLOB 'chain:*' AND held.key>?1
                    ORDER BY held.key LIMIT 32",
                    )?;
                    let fires = statement
                        .query_map([cursor], |row| {
                            Ok(HeldFire {
                                id: text_column(row, 0, |text| WorkflowDefinitionId::new(&text))?,
                                key: row.get(1)?,
                                root: text_column(row, 2, |text| WorkflowRunId::new(&text))?,
                                keep: row.get(3)?,
                                queued: text_column(row, 4, |text| serde_json::from_str(&text))?,
                            })
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok::<_, PortError>(fires)
                })
                .await?;
            let Some(last) = page.last() else {
                return Ok(());
            };
            cursor = last.key.clone();
            let full = page.len() == 32;
            for held in page {
                if self.stop.is_cancelled() {
                    return Ok(());
                }
                let Some(armed) = self.armed.get(&held.id) else {
                    continue;
                };
                if !held.queued.matches(armed) {
                    self.services
                        .writer
                        .write(vec![armed.definition.clear_state(&held.key)])
                        .await?;
                    self.services.engine.close_unheld_chain_cards().await?;
                    continue;
                }
                if held.keep.is_none() && !asked.insert(held.root) {
                    continue;
                }
                if let Err(error) = armed.resolve(&self.services, held).await {
                    self.retry.chains = true;
                    self.retry.schedule();
                    tracing::error!(
                        id = %armed.definition.id, error = error.as_ref() as &(dyn Error + 'static), "a held workflow fire could not be resolved"
                    );
                }
            }
            if !full {
                return Ok(());
            }
        }
    }
}
