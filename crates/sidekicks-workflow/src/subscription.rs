//! A window opens one feed and reads the scheduler before any changes. The writer and the
//! scheduler enqueue only keys and exact occurrences. The reader projects a single keyed
//! row once the connection has credit, so an earlier pending state sees any later commit,
//! including a deletion. A missing row leaves the removal in its own place in the feed.

use crate::runs::cost::ChargeSource;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::Connection;
use sidekicks_contracts::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::new_run_hold::WorkflowNewRunHoldState;
use sidekicks_contracts::workflow::subscription::{
    WorkflowSubscribe, WorkflowSubscribeNotification as Notification, WorkflowSubscribeRequest,
};
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::events::session::followers::SessionEventFollowers;
use tokio::sync::watch;

use self::changes::{Change, Changes, Row};
use crate::definitions::library::WorkflowLibrary;
use crate::engine::WorkflowEngine;
use crate::not_found::WorkflowNotFound;
use crate::runs::store::{ProviderWords, ReadError, WorkflowRunStore, WorkflowRunStoreError};

mod changes;

pub(crate) use changes::WorkflowChanges;

/// Directory lookup supplied by the owner of the session table.
pub(crate) type SessionExists = fn(&Connection, &SessionId) -> rusqlite::Result<bool>;

/// Registers the shared run, step, definition, webhook and schedule subscription.
pub(crate) fn register(
    builder: &mut MethodRegistryBuilder,
    engine: &Arc<WorkflowEngine>,
    followers: &Arc<SessionEventFollowers>,
    words: Arc<ProviderWords>,
    session_exists: SessionExists,
) -> Result<(), RegistrationError> {
    let engine = Arc::clone(engine);
    let followers = Arc::clone(followers);
    builder.register_subscription::<WorkflowSubscribe, _>(move |request, _, subscription_id| {
        let engine = Arc::clone(&engine);
        let followers = Arc::clone(&followers);
        let words = Arc::clone(&words);
        async move {
            let changes = engine
                .definitions
                .changes_for_clients
                .follow(request.clone(), &followers)
                .await?;
            let pool = Arc::clone(&engine.reloader.pool);
            let definition = request.definition_id;
            if request.session_id.is_some() || definition.is_some() {
                pool.read(ReadLength::Short, move |connection| {
                    check_request(connection, &request, session_exists)
                })
                .await?;
            }
            let feed: Box<dyn Feed<Emission = Notification>> = Box::new(WorkflowFeed {
                changes,
                hold: engine.watch_new_run_hold(),
                definition,
                pool,
                words,
                first: true,
                canceled: None,
                charged: None,
                summary: None,
            });
            Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
        }
        .boxed()
    })
}

fn check_request(
    reader: &Connection,
    request: &WorkflowSubscribeRequest,
    session_exists: SessionExists,
) -> Result<(), ReadError> {
    if let Some(id) = request.session_id
        && !session_exists(reader, &id).map_err(WorkflowRunStoreError::from)?
    {
        return Err(WorkflowRunStoreError::Session(id).into());
    }
    if let Some(definition_id) = request.definition_id
        && !WorkflowLibrary::new(reader)
            .contains(definition_id)
            .map_err(WorkflowRunStoreError::from)?
    {
        return Err(
            WorkflowRunStoreError::NotFound(WorkflowNotFound::Definition { definition_id }).into(),
        );
    }
    Ok(())
}

struct WorkflowFeed {
    changes: Changes,
    hold: watch::Receiver<WorkflowNewRunHoldState>,
    definition: Option<WorkflowDefinitionId>,
    pool: Arc<DatabaseReadPool>,
    words: Arc<ProviderWords>,
    first: bool,
    canceled: Option<(WorkflowRunId, u64)>,
    charged: Option<ChargeCursor>,
    summary: Option<WorkflowRunId>,
}

struct ChargeCursor {
    session: SessionId,
    source: ChargeSource,
    after: Option<(WorkflowRunId, u64)>,
}

impl Feed for WorkflowFeed {
    type Emission = Notification;

    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<Notification>, HandlerError>> {
        async move {
            if gate.ready().await.is_err() {
                return Ok(None);
            }
            if std::mem::take(&mut self.first) {
                return Ok(Some(self.current_hold()));
            }
            loop {
                if self.hold.has_changed().unwrap_or(false) {
                    return Ok(Some(self.current_hold()));
                }
                let change = if let Some(run) = self.summary.take() {
                    Change::Row(Row::Run(run))
                } else if let Some(cursor) = self.charged.take() {
                    let ChargeCursor {
                        session,
                        source,
                        after,
                    } = cursor;
                    let step = self
                        .pool
                        .read(ReadLength::Short, move |reader| {
                            source
                                .next_step(reader, session, after)
                                .map_err(WorkflowRunStoreError::from)
                                .map_err(ReadError::from)
                        })
                        .await?;
                    let Some((run, index)) = step else { continue };
                    if matches!(source, ChargeSource::Price(_)) {
                        self.charged = Some(ChargeCursor {
                            session,
                            source,
                            after: step,
                        });
                    }
                    if after.is_none_or(|(previous, _)| previous != run) {
                        self.summary = Some(run);
                    }
                    Change::Row(Row::Step(run, index))
                } else if let Some((run, from)) = self.canceled {
                    let definition = self.definition;
                    let index = self
                        .pool
                        .read(ReadLength::Short, move |reader| {
                            WorkflowRunStore::new(reader)
                                .canceled_step(run, definition, from)
                                .map_err(ReadError::from)
                        })
                        .await?;
                    self.canceled = index.map(|index| (run, index + 1));
                    let Some(index) = index else { continue };
                    Change::Row(Row::Step(run, index))
                } else {
                    tokio::select! {
                        changed=self.hold.changed() => {
                            return Ok(changed.ok().map(|()| self.current_hold()));
                        },
                        change=self.changes.next()=>match change? {
                            Some(change)=>change,
                            None=>return Ok(None),
                        },
                    }
                };
                if let Some(frame) = self.project(change).await? {
                    return Ok(Some(frame));
                }
            }
        }
        .boxed()
    }
}

impl WorkflowFeed {
    fn current_hold(&mut self) -> Notification {
        let hold = self.hold.borrow_and_update();
        Notification::NewRunHold {
            held: hold.held,
            waiting_start_count: hold.waiting_start_count,
        }
    }

    async fn project(&mut self, change: Change) -> Result<Option<Notification>, HandlerError> {
        let definition = self.definition;
        let frame = match change {
            Change::Row(Row::Charge(session, source)) => {
                self.charged = Some(ChargeCursor {
                    session,
                    source,
                    after: None,
                });
                None
            }
            Change::Row(Row::Run(run)) => {
                self.pool
                    .read(ReadLength::Long, move |reader| {
                        WorkflowRunStore::new(reader)
                            .summary(run, definition)
                            .map(|row| row.map(|run| Notification::Run { run }))
                    })
                    .await?
            }
            Change::Row(Row::Step(workflow_run_id, index)) => {
                let words = Arc::clone(&self.words);
                self.pool
                    .read(ReadLength::Long, move |reader| {
                        WorkflowRunStore::new(reader)
                            .step(workflow_run_id, definition, index, &*words)
                            .map(|row| {
                                row.map(|step| Notification::Step {
                                    workflow_run_id,
                                    step: Box::new(step),
                                })
                            })
                    })
                    .await?
            }
            Change::Row(Row::Webhook(definition_id)) => {
                Some(Notification::WebhookChanged { definition_id })
            }
            Change::Row(Row::Definition(id)) => {
                self.pool
                    .read(ReadLength::Short, move |reader| {
                        Ok::<_, ReadError>(
                            WorkflowLibrary::new(reader)
                                .summary(id)
                                .map_err(WorkflowRunStoreError::from)?
                                .map(|definition| Notification::Definition { definition }),
                        )
                    })
                    .await?
            }
            Change::Row(Row::RemovedRun(id)) => Some(Notification::RunsRemoved {
                workflow_run_ids: BoundedVec::new(vec![id])
                    .expect("one deleted run is a nonempty list"),
            }),
            Change::Row(Row::RemovedDefinition(definition_id)) => {
                Some(Notification::DefinitionRemoved { definition_id })
            }
            Change::Schedule {
                definition_id,
                node_id,
                event,
                scheduled_at,
                next_fire_at,
            } => Some(Notification::Schedule {
                definition_id,
                node_id,
                event,
                scheduled_at,
                next_fire_at,
            }),
            Change::Row(Row::CanceledSteps(run)) => {
                self.canceled = Some((run, 0));
                None
            }
        };
        Ok(frame)
    }
}
