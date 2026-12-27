//! A single IPv4 loopback listener. Authenticate before receiving a delivery body.

use std::error::Error;
use std::io::ErrorKind;
use std::net::Ipv4Addr;
use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{Path, Request, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse as _, Response},
    routing::post,
};
use rusqlite::OptionalExtension as _;
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::wire::id::{UuidText, mint_uuid_v7};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::Port;
use sidekicks_contracts::workflow::definition::builder::{
    WorkflowWebhookFireOutcome, WorkflowWebhookGenerationId, WorkflowWebhookListenerState,
    WorkflowWebhookToken, WorkflowWebhookTokenRotateRequest, WorkflowWebhookTokenRotateResponse,
};
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowVersionId,
};
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::status::WorkflowRunStatus;
use sidekicks_contracts::workflow::run::trigger::{WorkflowStartedBy, WorkflowTriggerKind};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, mpsc, oneshot, watch},
};
use tokio_util::sync::CancellationToken;

use super::{
    Command, TriggerServices, Worker,
    delivery::{Delivery, Occurrence},
};
use crate::definitions::library::live_definition_statement;
use crate::engine::WorkflowEngine;
use crate::engine::ports::PortError;
use crate::not_found::WorkflowNotFound;

pub(super) mod intake;
mod receipts;

use intake::{Payload, SessionHookOutcome, SessionHooks, WebhookDigest};
pub(super) use receipts::Receipt;

type Reply = (StatusCode, Json<Value>);

#[derive(Clone, Copy)]
enum Route {
    Workflow,
    Session,
}

struct Target {
    id: WorkflowDefinitionId,
    version: WorkflowVersionId,
    generation: WorkflowWebhookGenerationId,
}

/// A verified delivery. The worker checks its generation in order with rotations.
pub(super) struct Call {
    target: Target,
    body: Result<Payload, StatusCode>,
    can_wait: bool,
    reply: oneshot::Sender<Result<Delivery, Reply>>,
}

/// The endpoint keeps one admission bound across port changes.
#[derive(Clone)]
pub(super) struct Endpoint {
    engine: Arc<WorkflowEngine>,
    sessions: Arc<dyn SessionHooks>,
    commands: mpsc::Sender<Command>,
    pool: Arc<DatabaseReadPool>,
    finished: watch::Receiver<()>,
    requests: Arc<Semaphore>,
    completions: Arc<Semaphore>,
    writer: Arc<DatabaseWriter>,
    stop: CancellationToken,
}

impl Endpoint {
    /// One response stream follows completed runs on the same service that started them.
    pub(super) fn new(
        services: &TriggerServices,
        commands: mpsc::Sender<Command>,
        finished: watch::Receiver<()>,
        stop: CancellationToken,
    ) -> Self {
        Self {
            engine: Arc::clone(&services.engine),
            sessions: Arc::clone(&services.session_hooks),
            pool: Arc::clone(&services.pool),
            commands,
            finished,
            requests: Arc::new(Semaphore::new(16)),
            completions: Arc::new(Semaphore::new(16)),
            writer: Arc::clone(&services.writer),
            stop,
        }
    }
}

/// The bind result belongs to a specific port save, even when its number is unchanged.
#[derive(Clone, Copy)]
pub(super) struct Binding {
    /// The port and the save revision this result answers.
    pub(super) setting: (Port, u64),
    /// What the operating system allowed.
    pub(super) state: WorkflowWebhookListenerState,
}

/// Binds only the configured loopback port. A failed listener waits for another explicit save.
pub(super) async fn listen<Configuration: Send + Sync + 'static>(
    mut ports: watch::Receiver<Configuration>,
    port_of: fn(&Configuration) -> (Port, u64),
    status: watch::Sender<Option<Binding>>,
    endpoint: Endpoint,
) {
    let stop = &endpoint.stop;
    let publish = |binding| {
        status.send_replace(Some(binding));
        endpoint
            .engine
            .definitions
            .changes_for_clients
            .webhook(None);
    };
    while !stop.is_cancelled() {
        let mut setting = port_of(&ports.borrow_and_update());
        let port = setting.0;
        let state = match TcpListener::bind((Ipv4Addr::LOCALHOST, port.get())).await {
            Ok(listener) => {
                let shutdown = stop.child_token();
                let active = Endpoint {
                    stop: shutdown.clone(),
                    ..endpoint.clone()
                };
                let app = Router::new()
                    .route(
                        "/hooks/{id}",
                        post(receive).layer(Extension(Route::Workflow)),
                    )
                    .route(
                        "/session-hooks/{id}",
                        post(receive).layer(Extension(Route::Session)),
                    )
                    .with_state(Arc::new(active));
                let serve = axum::serve(listener, app)
                    .with_graceful_shutdown(shutdown.clone().cancelled_owned());
                let mut serving = std::pin::pin!(async { serve.await });
                loop {
                    publish(Binding {
                        setting,
                        state: WorkflowWebhookListenerState::Listening,
                    });
                    let next = tokio::select! {
                        () = stop.cancelled() => None,
                        result = &mut serving => {
                            if let Err(error) = result {
                                tracing::error!(
                                    error = &error as &(dyn Error + 'static),
                                    "the workflow webhook listener stopped"
                                );
                            }
                            break Some(WorkflowWebhookListenerState::Unavailable);
                        },
                        changed = ports.wait_for(|current| port_of(current) != setting) => {
                            changed.ok().map(|current| port_of(&current))
                        },
                    };
                    // A save of the active port acknowledges that save without dropping requests.
                    if let Some(next) = next
                        && next.0 == port
                    {
                        setting = next;
                        continue;
                    }
                    status.send_replace(None);
                    shutdown.cancel();
                    if let Err(error) = serving.await {
                        tracing::error!(
                            error = &error as &(dyn Error + 'static),
                            "the workflow webhook listener failed to shut down"
                        );
                    }
                    if next.is_none() {
                        return;
                    }
                    break None;
                }
            }
            Err(error) => {
                tracing::warn!(
                    port = port.get(),
                    error = &error as &(dyn Error + 'static),
                    "workflow webhooks have no address"
                );
                Some(if error.kind() == ErrorKind::AddrInUse {
                    WorkflowWebhookListenerState::PortTaken
                } else {
                    WorkflowWebhookListenerState::Unavailable
                })
            }
        };
        if let Some(state) = state {
            publish(Binding { setting, state });
            tokio::select! {
                () = stop.cancelled() => return,
                changed = ports.wait_for(|current| port_of(current) != setting) => {
                    if changed.is_err() {
                        return;
                    }
                },
            }
            status.send_replace(None);
        }
    }
}

async fn receive(
    State(endpoint): State<Arc<Endpoint>>,
    Extension(route): Extension<Route>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let unavailable = || empty(StatusCode::SERVICE_UNAVAILABLE);
    let reply = tokio::select! {
        ()=endpoint.stop.cancelled()=>unavailable(),
        response=respond(&endpoint,route,id,request)=>match response{
            Ok(reply)=>reply,
            Err(error)=>{
                tracing::error!(
                    error = error.as_ref() as &(dyn Error + 'static),
                    "a webhook could not answer"
                );
                unavailable()
            }
        },
    };
    let mut response = reply.into_response();
    if response.status() == StatusCode::UNAUTHORIZED {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    response
}

fn empty(status: StatusCode) -> Reply {
    (status, Json(json!({})))
}

async fn respond(
    endpoint: &Endpoint,
    route: Route,
    id: String,
    request: Request,
) -> Result<Reply, PortError> {
    let Ok(intake) = Arc::clone(&endpoint.requests).try_acquire_owned() else {
        return Ok(empty(StatusCode::TOO_MANY_REQUESTS));
    };
    let digest = WebhookDigest::from_headers(request.headers());
    if let Route::Session = route {
        let Some(deliver) = Arc::clone(&endpoint.sessions)
            .authenticate(&id, &digest)
            .await?
        else {
            return Ok(empty(StatusCode::UNAUTHORIZED));
        };
        let payload = match intake::read(request).await {
            Ok(payload) => payload,
            Err(status) => return Ok(empty(status)),
        };
        let Some(key) = payload.delivery.filter(|_| payload.input.is_object()) else {
            return Ok(empty(StatusCode::BAD_REQUEST));
        };
        // A disconnect or port change must not separate a committed message from
        // its wake. The same admission bound covers the entire handoff.
        let outcome = tokio::spawn(async move {
            let _intake = intake;
            deliver(key, payload.input).await
        })
        .await??;
        return Ok(empty(match outcome {
            SessionHookOutcome::Queued => StatusCode::ACCEPTED,
            SessionHookOutcome::Duplicate => StatusCode::OK,
            SessionHookOutcome::Conflict => StatusCode::CONFLICT,
            SessionHookOutcome::Refused => StatusCode::FORBIDDEN,
            SessionHookOutcome::Invalid => StatusCode::BAD_REQUEST,
        }));
    }
    let Some(target) = endpoint.authenticate(id, digest).await? else {
        return Ok(unauthorized());
    };
    let body = intake::read(request).await;
    // Reserve a completion slot before issuing an on-finish start. A full set of long
    // waits cannot occupy intake, and immediate calls never require a completion slot.
    let completion = endpoint.completions.try_acquire().ok();
    let (reply, answer) = oneshot::channel();
    let call = Call {
        target,
        body,
        can_wait: completion.is_some(),
        reply,
    };
    let mut changes = endpoint.finished.clone();
    if endpoint.commands.send(Command::Hook(call)).await.is_err() {
        return Err("the workflow service stopped".into());
    }
    let answer = answer.await?;
    drop(intake);
    Ok(match answer {
        Ok(Delivery::Started(run)) => (
            StatusCode::ACCEPTED,
            Json(json!({"workflowRunId":run,"outcome":"started"})),
        ),
        Ok(Delivery::Waiting) => (StatusCode::ACCEPTED, Json(json!({"outcome":"waiting"}))),
        Ok(Delivery::Skipped) => (StatusCode::OK, Json(json!({"outcome":"skipped"}))),
        Ok(Delivery::Finish(run)) => loop {
            changes.borrow_and_update();
            if let Some(result) = result(endpoint, run).await? {
                break result;
            }
            changes.changed().await?;
        },
        Err(refusal) => refusal,
    })
}

async fn result(endpoint: &Endpoint, run: WorkflowRunId) -> Result<Option<Reply>, PortError> {
    let result = endpoint
        .pool
        .read(ReadLength::Short, move |connection| {
            Ok::<_,PortError>(connection.prepare_cached(
            "SELECT status,finished_at IS NOT NULL,summary FROM workflow_runs WHERE id=?1"
        )?.query_row([run.text().as_str()],|row|{
            Ok((text_column::<WorkflowRunStatus,_>(row,0,closed_word)?,
                row.get::<_,bool>(1)?,row.get::<_,Option<String>>(2)?))
        }).optional()?)
        })
        .await?;
    Ok(match result {
        None => Some((StatusCode::GONE, Json(json!({"workflowRunId":run})))),
        Some((status, true, summary)) => {
            let items = if status == WorkflowRunStatus::Succeeded {
                endpoint.engine.terminal_items(run).await?
            } else {
                Vec::new()
            };
            Some((
                StatusCode::OK,
                Json(json!({"workflowRunId":run,"status":status,"summary":summary,"items":items})),
            ))
        }
        Some((_, false, _)) => None,
    })
}

/// Replaces only the displayed generation on the displayed saved webhook.
/// A stale request leaves the token unchanged. Only a successful write returns the new secret.
pub(super) async fn rotate(
    services: &TriggerServices,
    request: WorkflowWebhookTokenRotateRequest,
) -> Result<WorkflowWebhookTokenRotateResponse, HandlerError> {
    let definition_id = request.definition_id;
    let (token, digest) = WebhookDigest::issue().map_err(HandlerError::Internal)?;
    let created_at = WireInstant::now();
    let generation_id = WorkflowWebhookGenerationId::try_from(mint_uuid_v7())
        .expect("a minted UUID is a webhook generation id");
    let expected = request.expected_generation_id.map(|id| id.text());
    let insert = WriteStatement {
        sql: "INSERT INTO workflow_webhook_tokens
                (definition_id,generation_id,token_hash,created_at)
             SELECT d.id,@generation,@hash,@at FROM workflow_definitions d
             LEFT JOIN workflow_webhook_tokens t ON t.definition_id=d.id
             WHERE d.id=@id AND json_extract(d.definition_body,'$.trigger.kind')='trigger.webhook'
                AND @version=(SELECT id FROM workflow_versions WHERE definition_id=d.id
                              ORDER BY version_number DESC LIMIT 1)
                AND t.generation_id IS @expected
             ON CONFLICT(definition_id) DO UPDATE
                SET generation_id=@generation,token_hash=@hash,created_at=@at,last_used_at=NULL"
            .into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", definition_id.text().as_str()),
            text_binding("@version", request.workflow_version_id.text().as_str()),
            nullable_text_binding("@expected", expected.as_ref().map(UuidText::as_str)),
            text_binding("@generation", generation_id.text().as_str()),
            text_binding("@hash", &digest.stored()),
            text_binding("@at", created_at.as_str()),
        ]),
        expected_row_count: None,
    };
    let result = match services
        .writer
        .write(vec![live_definition_statement(definition_id), insert])
        .await
    {
        Ok(results) => results,
        Err(WriteError::Refused { .. }) => {
            return Err(DomainError::from(WorkflowNotFound::Definition { definition_id }).into());
        }
        Err(error) => return Err(HandlerError::Internal(Box::new(error))),
    };
    if result[1].row_count == 0 {
        return Err(DomainError::new(
            "The webhook or its token has changed.",
            RefusalCode::WorkflowWebhookTokenStale,
        )
        .into());
    }
    services
        .engine
        .definitions
        .changes_for_clients
        .webhook(Some(definition_id));
    Ok(WorkflowWebhookTokenRotateResponse {
        definition_id,
        generation_id,
        token: WorkflowWebhookToken::new(token).expect("32 bytes make a nonempty token"),
        created_at,
    })
}

/// Records the latest call, including refusals before any token exists.
pub(super) fn record(
    id: WorkflowDefinitionId,
    version: WorkflowVersionId,
    at: &WireInstant,
    outcome: WorkflowWebhookFireOutcome,
) -> WriteStatement {
    WriteStatement {
        sql: "UPDATE workflow_definitions SET webhook_last_fire_at=@at,
                webhook_last_fire_outcome=@outcome
                WHERE id=@id AND deleted_at IS NULL
                AND json_extract(definition_body,'$.trigger.kind')='trigger.webhook'
                AND @version=(SELECT id FROM workflow_versions WHERE definition_id=@id
                              ORDER BY version_number DESC LIMIT 1)"
            .into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", id.text().as_str()),
            text_binding("@version", version.text().as_str()),
            text_binding("@at", at.as_str()),
            text_binding("@outcome", <&'static str>::from(outcome)),
        ]),
        expected_row_count: None,
    }
}

/// Completes the original waiting call only while it is still the latest. A disarm or
/// reconfiguration drops the whole queue, so it settles whichever call was waiting.
pub(super) fn settle_waiting(
    id: WorkflowDefinitionId,
    at: Option<&WireInstant>,
    outcome: WorkflowWebhookFireOutcome,
) -> WriteStatement {
    WriteStatement {
        sql: "UPDATE workflow_definitions SET webhook_last_fire_outcome=@outcome
              WHERE id=@id AND webhook_last_fire_outcome='waiting'
                AND (@at IS NULL OR webhook_last_fire_at=@at)"
            .into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", id.text().as_str()),
            nullable_text_binding("@at", at.map(WireInstant::as_str)),
            text_binding("@outcome", <&'static str>::from(outcome)),
        ]),
        expected_row_count: None,
    }
}

impl Endpoint {
    async fn authenticate(
        &self,
        address: String,
        digest: WebhookDigest,
    ) -> Result<Option<Target>, PortError> {
        let saved = self
            .pool
            .read(ReadLength::Short, move |connection| {
                Ok::<_, PortError>(
                    connection
                        .prepare_cached(
                            "SELECT d.id,
                                (SELECT id FROM workflow_versions WHERE definition_id=d.id
                                    ORDER BY version_number DESC LIMIT 1),
                                t.token_hash,t.generation_id
                             FROM workflow_definitions d
                             LEFT JOIN workflow_webhook_tokens t ON t.definition_id=d.id
                             WHERE d.id=?1 AND d.deleted_at IS NULL
                                AND json_extract(d.definition_body,'$.trigger.kind')
                                    ='trigger.webhook'",
                        )?
                        .query_row([address], |row| {
                            Ok((
                                text_column(row, 0, |text| WorkflowDefinitionId::new(&text))?,
                                text_column(row, 1, |text| WorkflowVersionId::new(&text))?,
                                row.get::<_, Option<String>>(2)?,
                                optional_text_column(row, 3, |text| {
                                    WorkflowWebhookGenerationId::new(&text)
                                })?,
                            ))
                        })
                        .optional()?,
                )
            })
            .await?;
        let matches = digest.matches(
            saved
                .as_ref()
                .and_then(|(_, _, hash, _)| hash.as_deref())
                .unwrap_or_default(),
        );
        let Some((id, version, _, Some(generation))) = saved.as_ref().filter(|_| matches) else {
            if let Some((id, version, _, _)) = saved {
                let mismatch = record(
                    id,
                    version,
                    &WireInstant::now(),
                    WorkflowWebhookFireOutcome::TokenMismatch,
                );
                match self.writer.write(vec![mismatch]).await {
                    Ok(result) if result[0].row_count != 0 => {
                        self.engine
                            .definitions
                            .changes_for_clients
                            .webhook(Some(id));
                    }
                    Ok(_) => {}
                    // The caller must receive the same refusal even if recording it failed.
                    Err(error) => tracing::error!(
                        error = &error as &(dyn Error + 'static),
                        "a refused webhook call could not be recorded"
                    ),
                }
            }
            return Ok(None);
        };
        Ok(Some(Target {
            id: *id,
            version: *version,
            generation: *generation,
        }))
    }
}

impl Worker {
    /// Admit in order with other calls, rotations and disables.
    pub(super) async fn webhook(&mut self, call: Call) {
        let answer = self
            .admit(call.target, call.body, call.can_wait)
            .await
            .unwrap_or_else(|error| {
                tracing::error!(
                    error = error.as_ref() as &(dyn Error + 'static),
                    "a webhook could not start its workflow"
                );
                Err(empty(StatusCode::SERVICE_UNAVAILABLE))
            });
        let _unheard = call.reply.send(answer);
    }

    async fn admit(
        &mut self,
        target: Target,
        body: Result<Payload, StatusCode>,
        can_wait: bool,
    ) -> Result<Result<Delivery, Reply>, PortError> {
        let Target {
            id,
            version,
            generation,
        } = target;
        let used = self
            .services
            .writer
            .write(vec![WriteStatement {
                sql: "UPDATE workflow_webhook_tokens SET last_used_at=@at
                    WHERE definition_id=@id AND generation_id=@generation"
                    .into(),
                bindings: StatementBindings::Named(vec![
                    text_binding("@id", id.text().as_str()),
                    text_binding("@at", WireInstant::now().as_str()),
                    text_binding("@generation", generation.text().as_str()),
                ]),
                expected_row_count: None,
            }])
            .await?;
        if used[0].row_count == 0 {
            return Ok(Err(unauthorized()));
        }
        // Accepted calls persist their outcome in the trigger transaction. Record refusals
        // separately against this saved version, so a replacement never inherits them.
        let delivery = body.as_ref().ok().and_then(|payload| {
            payload.delivery.as_ref().map(|key| Receipt {
                id: key.clone(),
                generation,
                body: payload.hash,
            })
        });
        if let Some(request) = &delivery
            && let Some(prior) = request.prior(&self.services.pool, id).await?
        {
            self.publish_call(id);
            if !can_wait && matches!(prior, Ok(Delivery::Finish(_))) {
                return Ok(Err(empty(StatusCode::TOO_MANY_REQUESTS)));
            }
            return Ok(prior);
        }
        let result = self
            .deliver_webhook(id, version, body, delivery.as_ref(), can_wait)
            .await;
        let refusal = match &result {
            Ok(Ok(_)) => None,
            Ok(Err((outcome, _))) => Some(*outcome),
            Err(_) => Some(WorkflowWebhookFireOutcome::Refused),
        };
        if let Some(outcome) = refusal {
            let refused = record(id, version, &WireInstant::now(), outcome);
            let updated = self.services.writer.write(vec![refused]).await;
            self.publish_call(id);
            updated?;
        } else {
            self.publish_call(id);
        }
        Ok(result?.map_err(|(_, reply)| reply))
    }

    fn publish_call(&self, id: WorkflowDefinitionId) {
        self.services
            .engine
            .definitions
            .changes_for_clients
            .webhook(Some(id));
    }

    async fn deliver_webhook(
        &mut self,
        id: WorkflowDefinitionId,
        version: WorkflowVersionId,
        body: Result<Payload, StatusCode>,
        request: Option<&Receipt>,
        can_wait: bool,
    ) -> Result<Result<Delivery, (WorkflowWebhookFireOutcome, Reply)>, PortError> {
        let Some(armed) = self
            .armed
            .get_mut(&id)
            .filter(|armed| armed.definition.kind == WorkflowTriggerKind::Webhook)
        else {
            return Ok(Err((
                WorkflowWebhookFireOutcome::Disabled,
                (StatusCode::CONFLICT, Json(json!({"outcome":"disabled"}))),
            )));
        };
        if armed.definition.version != version {
            return Err("The saved workflow changed before delivery.".into());
        }
        let payload = match body {
            Ok(payload) => payload,
            Err(status) => {
                return Ok(Err((
                    WorkflowWebhookFireOutcome::InvalidBody,
                    empty(status),
                )));
            }
        };
        if armed.options.on_finish() && !can_wait {
            return Ok(Err((
                WorkflowWebhookFireOutcome::Refused,
                empty(StatusCode::TOO_MANY_REQUESTS),
            )));
        }
        let fire = Occurrence::new(
            WireInstant::now(),
            payload.input,
            WorkflowStartedBy::Webhook {},
        );
        Ok(Ok(armed.deliver(&self.services, fire, request).await?))
    }
}

fn unauthorized() -> Reply {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"code":RefusalCode::WorkflowWebhookTokenMismatch.as_str()})),
    )
}
