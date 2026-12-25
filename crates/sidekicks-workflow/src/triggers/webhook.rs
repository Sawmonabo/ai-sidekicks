//! A single IPv4 loopback listener. Only a token digest crosses into the trigger worker.

use std::error::Error;
use std::io::ErrorKind;
use std::net::Ipv4Addr;
use std::sync::Arc;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{FromRequest as _, Path, Request, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse as _, Response},
    routing::post,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::OptionalExtension as _;
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::Port;
use sidekicks_contracts::workflow::definition::builder::{
    WorkflowWebhookListenerState, WorkflowWebhookToken, WorkflowWebhookTokenRotateResponse,
};
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::definition::methods::WorkflowWebhookFireOutcome;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::status::WorkflowRunStatus;
use sidekicks_contracts::workflow::run::trigger::{WorkflowStartedBy, WorkflowTriggerKind};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{closed_word, text_column};
use subtle::ConstantTimeEq as _;
use tokio::{
    net::TcpListener,
    sync::{Semaphore, mpsc, oneshot, watch},
};
use tokio_util::sync::CancellationToken;

use super::{
    Command, TriggerServices, Worker,
    delivery::{Delivery, Occurrence},
};
use crate::engine::WorkflowEngine;
use crate::engine::ports::PortError;
use crate::not_found::WorkflowNotFound;

type Reply = (StatusCode, Json<Value>);

/// A request awaiting token verification and admission.
pub(super) struct Call {
    id: String,
    digest: blake3::Hash,
    body: Bytes,
    reply: oneshot::Sender<Result<Delivery, Reply>>,
}

/// The endpoint keeps one admission bound across port changes.
#[derive(Clone)]
pub(super) struct Endpoint {
    engine: Arc<WorkflowEngine>,
    commands: mpsc::Sender<Command>,
    pool: Arc<DatabaseReadPool>,
    finished: watch::Receiver<()>,
    requests: Arc<Semaphore>,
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
            pool: Arc::clone(&services.pool),
            commands,
            finished,
            requests: Arc::new(Semaphore::new(16)),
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
                    .route("/hooks/{id}", post(receive))
                    .with_state(Arc::new(active));
                let serve = axum::serve(listener, app)
                    .with_graceful_shutdown(shutdown.clone().cancelled_owned());
                let mut serving = std::pin::pin!(async { serve.await });
                loop {
                    status.send_replace(Some(Binding {
                        setting,
                        state: WorkflowWebhookListenerState::Listening,
                    }));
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
            status.send_replace(Some(Binding { setting, state }));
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
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let Ok(_request) = endpoint.requests.try_acquire() else {
        return (StatusCode::TOO_MANY_REQUESTS, Json(json!({}))).into_response();
    };
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"))
        .map_or("", |(_, token)| token.trim());
    let digest = blake3::hash(token.as_bytes());
    let unavailable = || (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
    let reply = tokio::select! {
        ()=endpoint.stop.cancelled()=>unavailable(),
        response=respond(&endpoint,id,digest,request)=>match response{
            Ok(reply)=>reply,
            Err(error)=>{
                tracing::error!(
                    error = error.as_ref() as &(dyn Error + 'static),
                    "a workflow webhook could not answer"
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

async fn respond(
    endpoint: &Endpoint,
    id: String,
    digest: blake3::Hash,
    request: Request,
) -> Result<Reply, PortError> {
    let body = match Bytes::from_request(request, &()).await {
        Ok(body) => body,
        Err(error) => return Ok((error.status(), Json(json!({"message":error.body_text()})))),
    };
    let (reply, answer) = oneshot::channel();
    let call = Call {
        id,
        digest,
        body,
        reply,
    };
    let mut changes = endpoint.finished.clone();
    if endpoint.commands.send(Command::Hook(call)).await.is_err() {
        return Err("the workflow service stopped".into());
    }
    Ok(match answer.await? {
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

/// Replaces the saved digest and returns the new secret exactly once.
pub(super) async fn rotate(
    services: &TriggerServices,
    definition_id: WorkflowDefinitionId,
) -> Result<WorkflowWebhookTokenRotateResponse, HandlerError> {
    let mut random = [0; 32];
    getrandom::fill(&mut random)
        .map_err(|error| HandlerError::Internal(error.to_string().into()))?;
    let token = URL_SAFE_NO_PAD.encode(random);
    let digest = blake3::hash(token.as_bytes());
    let created_at = WireInstant::now();
    let insert = WriteStatement {
        sql: "INSERT INTO workflow_webhook_tokens(definition_id,token_hash,created_at)
             SELECT id,@hash,@at FROM workflow_definitions WHERE id=@id AND deleted_at IS NULL
                AND json_extract(definition_body,'$.trigger.kind')='trigger.webhook'
             ON CONFLICT(definition_id) DO UPDATE
                SET token_hash=@hash,created_at=@at,last_used_at=NULL"
            .into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", definition_id.text().as_str()),
            text_binding("@hash", digest.to_hex().as_str()),
            text_binding("@at", created_at.as_str()),
        ]),
        expected_row_count: None,
    };
    let result = services
        .writer
        .write(vec![insert])
        .await
        .map_err(|error| HandlerError::Internal(Box::new(error)))?;
    if result[0].row_count == 0 {
        return Err(DomainError::from(WorkflowNotFound::Definition { definition_id }).into());
    }
    Ok(WorkflowWebhookTokenRotateResponse {
        definition_id,
        token: WorkflowWebhookToken::new(token).expect("32 bytes make a nonempty token"),
        created_at,
    })
}

/// Records the latest call, including refusals before any token exists.
pub(super) fn record(
    id: WorkflowDefinitionId,
    outcome: WorkflowWebhookFireOutcome,
) -> WriteStatement {
    WriteStatement {
        sql: "UPDATE workflow_definitions SET webhook_last_fire_at=@at,
                webhook_last_fire_outcome=@outcome
                WHERE id=@id AND deleted_at IS NULL
                AND json_extract(definition_body,'$.trigger.kind')='trigger.webhook'"
            .into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", id.text().as_str()),
            text_binding("@at", WireInstant::now().as_str()),
            text_binding("@outcome", <&'static str>::from(outcome)),
        ]),
        expected_row_count: None,
    }
}

impl Worker {
    /// Authenticates and dispatches a call in the same order as rotations and disables.
    pub(super) async fn webhook(&mut self, call: Call) {
        let Call {
            id,
            digest,
            body,
            reply,
        } = call;
        let answer = self
            .authenticate(id, digest, body)
            .await
            .unwrap_or_else(|error| {
                tracing::error!(
                    error = error.as_ref() as &(dyn Error + 'static),
                    "a webhook could not start its workflow"
                );
                Err((StatusCode::SERVICE_UNAVAILABLE, Json(json!({}))))
            });
        let _unheard = reply.send(answer);
    }

    async fn authenticate(
        &mut self,
        address: String,
        digest: blake3::Hash,
        body: Bytes,
    ) -> Result<Result<Delivery, Reply>, PortError> {
        let id = WorkflowDefinitionId::new(&address).ok();
        let saved: Option<String> = self
            .services
            .pool
            .read(ReadLength::Short, move |connection| {
                Ok::<_, PortError>(
                    connection
                        .prepare_cached(
                            "SELECT token_hash FROM workflow_webhook_tokens t
                JOIN workflow_definitions d ON t.definition_id=d.id
                WHERE d.id=?1 AND d.deleted_at IS NULL
                  AND json_extract(d.definition_body,'$.trigger.kind')='trigger.webhook'",
                        )?
                        .query_row([address], |row| row.get(0))
                        .optional()?,
                )
            })
            .await?;
        let kept = saved.as_deref().map(blake3::Hash::from_hex).transpose()?;
        let expected = kept.unwrap_or_else(|| blake3::Hash::from_bytes([0; 32]));
        let matches = bool::from(expected.as_bytes().ct_eq(digest.as_bytes()));
        let Some(id) = id.filter(|_| matches && kept.is_some()) else {
            if let Some(id) = id {
                self.services
                    .writer
                    .write(vec![record(id, WorkflowWebhookFireOutcome::TokenMismatch)])
                    .await?;
            }
            return Ok(Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({"code":RefusalCode::WorkflowWebhookTokenMismatch.as_str()})),
            )));
        };
        self.services
            .writer
            .write(vec![WriteStatement {
                sql: "UPDATE workflow_webhook_tokens SET last_used_at=@at
                    WHERE definition_id=@id AND token_hash=@hash"
                    .into(),
                bindings: StatementBindings::Named(vec![
                    text_binding("@id", id.text().as_str()),
                    text_binding("@at", WireInstant::now().as_str()),
                    text_binding("@hash", digest.to_hex().as_str()),
                ]),
                expected_row_count: Some(1),
            }])
            .await?;
        let Some(armed) = self
            .armed
            .get_mut(&id)
            .filter(|armed| armed.definition.kind == WorkflowTriggerKind::Webhook)
        else {
            return Ok(Err((
                StatusCode::CONFLICT,
                Json(json!({"outcome":"disabled"})),
            )));
        };
        let input = if body.is_empty() {
            json!({})
        } else {
            match serde_json::from_slice(&body) {
                Ok(input) => input,
                Err(_) => {
                    return Ok(Err((
                        StatusCode::BAD_REQUEST,
                        Json(json!({"message":"Send a JSON body."})),
                    )));
                }
            }
        };
        let fire = Occurrence::new(WireInstant::now(), input, WorkflowStartedBy::Webhook {});
        Ok(Ok(armed.deliver(&self.services, fire, false).await?))
    }
}
