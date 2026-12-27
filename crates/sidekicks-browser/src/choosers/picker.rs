//! A device receives the picker's question. Only Chromium creates a handle. Bindings never
//! name a host path and a saved handle keeps its original device across navigation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use serde::Deserialize;
use serde_json::{Value, json};
use sidekicks_contracts::preview::screencast::PreviewFileChooserMode;
use sidekicks_contracts::preview::staging::PREVIEW_FILE_PART_MAX_BYTES;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::cdp::{CALL_TIMEOUT, Connection, Page, Result, field};
use crate::input_owner::Owner;
use crate::pages::Refusal;
use crate::screencast::DeviceInput;

mod disk;
mod handoff;

const DATABASE_PREFIX: &str = "sidekicks-preview-picks-";
const SCRIPT: &str = include_str!("picker/handles.js");
const MAX_CALLS: usize = 32;

/// One inspected page, including its dedicated workers and separately attached frames.
pub(crate) struct Pickers {
    binding: String,
    database: String,
    headless: OnceLock<bool>,
    targets: Mutex<HashMap<String, Target>>,
    available: Arc<Semaphore>,
    disk: Arc<AsyncMutex<disk::Staging>>,
    drop: AsyncMutex<()>,
}

#[derive(Default)]
struct Target {
    worker_origin: Option<String>,
    contexts: HashMap<i64, Arc<Context>>,
}

struct Context {
    session: String,
    unique: String,
    origin: String,
    cancel: CancellationToken,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    id: String,
    request: Request,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum Request {
    Choose {
        mode: PreviewFileChooserMode,
        accept: Option<NonEmptyText>,
    },
    Save {
        name: String,
    },
    Handles,
    Edit {
        location: disk::Location,
        change: disk::Change,
    },
}

enum Source {
    Device(Box<DeviceInput>),
    Native,
    Cancel,
}

impl Default for Pickers {
    fn default() -> Self {
        Self {
            binding: format!("__picker{}", mint_uuid_v7().simple()),
            database: format!("{DATABASE_PREFIX}{}", mint_uuid_v7()),
            headless: OnceLock::new(),
            targets: Mutex::default(),
            available: Arc::new(Semaphore::new(MAX_CALLS)),
            disk: Arc::default(),
            drop: AsyncMutex::default(),
        }
    }
}

/// Exclude transient handle references from the site's mode-to-mode data copy.
pub(crate) fn transient_database(name: &str) -> bool {
    name.strip_prefix(DATABASE_PREFIX).is_some_and(|id| {
        uuid::Uuid::parse_str(id)
            .is_ok_and(|value| value.get_version_num() == 7 && value.to_string() == id)
    })
}

/// Install in the main world, before the host lets a newly attached target run its own script.
pub(crate) async fn install(
    connection: &Connection,
    session: &str,
    worker: bool,
    headless: bool,
    owner: &Arc<Owner>,
) -> Result<()> {
    let pickers = &owner.pickers;
    if *pickers.headless.get_or_init(|| headless) != headless {
        return Err(Refusal::NoPage.into());
    }
    let config = json!({
        "binding": pickers.binding, "database": pickers.database, "headless":headless,
        "partSize":PREVIEW_FILE_PART_MAX_BYTES, "capacity":MAX_CALLS,
        "admissionMs":CALL_TIMEOUT.as_millis()
    });
    let source = format!("(function(){{ {SCRIPT}\n}}).call({config})");
    if worker {
        connection
            .call(Some(session), "Runtime.enable", json!({}))
            .await?;
    }
    connection
        .call(
            Some(session),
            "Runtime.addBinding",
            json!({"name":pickers.binding}),
        )
        .await?;
    if worker {
        let response = connection
            .call(
                Some(session),
                "Runtime.evaluate",
                json!({"expression":source}),
            )
            .await?;
        if response.get("exceptionDetails").is_some() {
            return Err("Couldn't attach the worker's file picker.".into());
        }
        // Auto-attach applies to immediate children only.
        connection
            .call(
                Some(session),
                "Target.setAutoAttach",
                json!({
                    "autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true,
                    "filter":[{"type":"worker"}]
                }),
            )
            .await?;
    } else {
        connection
            .call(
                Some(session),
                "Page.addScriptToEvaluateOnNewDocument",
                json!({"source":source,"runImmediately":true}),
            )
            .await?;
    }
    Ok(())
}

/// Retire every context and forget this page's references without clearing site storage.
pub(crate) async fn release(page: &Page) {
    let pickers = &page.input_owner().pickers;
    pickers.available.close();
    pickers.retire(|_, _| true);
    let origins = pickers.disk.lock().await.clear();
    for origin in origins {
        if let Err(error) = page
            .send(
                "IndexedDB.deleteDatabase",
                json!({"securityOrigin":origin,"databaseName":pickers.database}),
            )
            .await
        {
            tracing::debug!(
                error = error.as_ref(),
                "Couldn't release the page's picker references"
            );
        }
    }
}

/// Process context ownership on the debugger reader. Never block it on script, disk or a person.
pub(crate) fn observe(
    connection: &Arc<Connection>,
    session: &str,
    method: &str,
    params: &Value,
    owner: &Arc<Owner>,
) -> Result<()> {
    let pickers = &owner.pickers;
    if pickers.available.is_closed() {
        return Ok(());
    }
    match method {
        "Target.attachedToTarget" if params["targetInfo"]["type"] == "worker" => {
            let origin = params["targetInfo"]["url"]
                .as_str()
                .and_then(|address| url::Url::parse(address).ok())
                .map(|url| url.origin().ascii_serialization());
            let child = field(params, "sessionId")?;
            lock(&pickers.targets)
                .entry(child.to_owned())
                .or_default()
                .worker_origin = origin;
        }
        "Runtime.executionContextCreated" => {
            let context = &params["context"];
            if context["auxData"]["isDefault"] == false {
                return Ok(());
            }
            let Some(id) = context["id"].as_i64() else {
                return Ok(());
            };
            let Some(unique) = context["uniqueId"].as_str() else {
                return Ok(());
            };
            let mut targets = lock(&pickers.targets);
            let target = targets.entry(session.to_owned()).or_default();
            let origin = context["origin"]
                .as_str()
                .filter(|origin| !origin.is_empty())
                .or(target.worker_origin.as_deref())
                .unwrap_or_default()
                .to_owned();
            let context = Arc::new(Context {
                session: session.to_owned(),
                unique: unique.to_owned(),
                origin,
                cancel: connection.lifetime().child_token(),
            });
            if let Some(old) = target.contexts.insert(id, context) {
                old.cancel.cancel();
            }
        }
        "Runtime.executionContextDestroyed" => {
            pickers
                .retire(|s, id| s == session && Some(id) == params["executionContextId"].as_i64());
        }
        "Runtime.executionContextsCleared" => pickers.retire(|s, _| s == session),
        "Target.detachedFromTarget" => {
            if let Some(child) = params["sessionId"].as_str() {
                pickers.retire(|s, _| s == child);
                lock(&pickers.targets).remove(child);
            }
        }
        "Runtime.bindingCalled" if params["name"] == pickers.binding => {
            let Some(id) = params["executionContextId"].as_i64() else {
                return Ok(());
            };
            let Some(context) = lock(&pickers.targets)
                .get(session)
                .and_then(|target| target.contexts.get(&id))
                .cloned()
            else {
                return Ok(());
            };
            let Ok(permit) = pickers.available.clone().try_acquire_owned() else {
                return Ok(());
            };
            let payload = field(params, "payload")?;
            if payload.len() > 2 * PREVIEW_FILE_PART_MAX_BYTES {
                return Ok(());
            }
            // Other page scripts can also emit binding events. Malformed input is never a
            // protocol failure of the debugger connection.
            let Ok(call) = serde_json::from_str::<Call>(payload) else {
                return Ok(());
            };
            let source = match owner.device(None) {
                Some(device) => Source::Device(Box::new(device)),
                None if owner.agent() || !pickers.headless() => Source::Native,
                None => Source::Cancel,
            };
            let connection = Arc::clone(connection);
            let owner = Arc::clone(owner);
            tokio::spawn(async move {
                let _permit = permit;
                // Admit only the pending request in the still-live injected wrapper. A stale or
                // busy binding times out before opening, never while the user decides.
                let ready = context
                    .evaluate(&connection, &owner.pickers, json!([call.id, "begin"]))
                    .await;
                if !matches!(ready, Ok(Value::Bool(true))) {
                    return;
                }
                let result = context
                    .serve(&connection, &owner, source, &call.id, call.request)
                    .await;
                if context.cancel.is_cancelled() {
                    return;
                }
                let value = match result {
                    Ok(value) => value,
                    Err(error) => {
                        tracing::debug!(error = error.as_ref(), "Preview file operation ended");
                        Value::Null
                    }
                };
                if let Err(error) = context
                    .evaluate(
                        &connection,
                        &owner.pickers,
                        json!([call.id, "reply", value]),
                    )
                    .await
                {
                    tracing::debug!(error = error.as_ref(), "The picker document left");
                }
            });
        }
        _ => {}
    }
    Ok(())
}

impl Pickers {
    fn headless(&self) -> bool {
        self.headless.get().copied().unwrap_or(false)
    }

    fn retire(&self, matches: impl Fn(&str, i64) -> bool) {
        let mut retired = false;
        for (session, target) in lock(&self.targets).iter_mut() {
            target.contexts.retain(|id, context| {
                if matches(session, *id) {
                    retired = true;
                    context.cancel.cancel();
                    false
                } else {
                    true
                }
            });
        }
        if !retired {
            return;
        }
        let disk = Arc::clone(&self.disk);
        tokio::spawn(async move {
            disk.lock().await.discard_closed();
        });
    }
}

impl Context {
    async fn evaluate(
        &self,
        connection: &Connection,
        pickers: &Pickers,
        args: Value,
    ) -> Result<Value> {
        if self.cancel.is_cancelled() {
            return Err(Refusal::NoPage.into());
        }
        let code = format!("globalThis.{}({args})", pickers.binding);
        let result = connection
            .call(
                Some(&self.session),
                "Runtime.evaluate",
                json!({"uniqueContextId":self.unique,"expression":code,"awaitPromise":true,
                    "returnByValue":true}),
            )
            .await?;
        if result.get("exceptionDetails").is_some() {
            return Err(Refusal::NoPage.into());
        }
        Ok(result["result"]["value"].clone())
    }

    async fn serve(
        &self,
        connection: &Connection,
        owner: &Arc<Owner>,
        source: Source,
        id: &str,
        request: Request,
    ) -> Result<Value> {
        if self.cancel.is_cancelled() {
            return Err(Refusal::NoPage.into());
        }
        match request {
            Request::Handles => Ok(owner.pickers.disk.lock().await.handles(&self.origin)),
            Request::Edit { location, change } => self.edit(owner, location, change).await,
            Request::Choose { .. } | Request::Save { .. } => match source {
                Source::Cancel => Ok(Value::Null),
                Source::Native => Ok(json!("native")),
                Source::Device(device) => self.pick(connection, owner, &device, id, request).await,
            },
        }
    }
}
