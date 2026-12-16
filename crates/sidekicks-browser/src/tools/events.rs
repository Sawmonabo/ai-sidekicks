//! Only read the bounded transcript a tool asked for. Paused requests and tool replies are
//! dispatched as they arrive, separately from reads holding the session's tab lock.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use rmcp::model::Tool;
use serde_json::{Value, json};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Semaphore, broadcast};

use super::network::Settings;
use crate::cdp::{Connection, Page, Result, field};

const RECORD_LIMIT: usize = 500;
const TEXT_LIMIT: usize = 4096;

struct Observers {
    settings: Arc<Settings>,
    changed: Box<dyn Fn() + Send + Sync>,
}

/// One page's bounded record of console, dialog, network and dynamic tool events.
pub(crate) struct Events {
    connection: Weak<Connection>,
    session: String,
    observers: OnceLock<Observers>,
    paused: Arc<Semaphore>,
    tools: Mutex<BTreeMap<String, Value>>,
    replies: broadcast::Sender<Value>,
    console: Mutex<VecDeque<(String, String)>>,
    requests: Mutex<VecDeque<Request>>,
    dialog: Mutex<Option<Value>>,
    chooser: Mutex<Option<Value>>,
}

struct Request {
    id: String,
    method: String,
    url: String,
    kind: String,
    status: String,
    headers: String,
    response_headers: String,
}

impl Events {
    /// A weak connection keeps an ended target from holding its browser open.
    pub(crate) fn new(connection: Weak<Connection>, session: String) -> Self {
        Self {
            connection,
            session,
            observers: OnceLock::new(),
            paused: Arc::new(Semaphore::new(128)),
            tools: Mutex::default(),
            replies: broadcast::channel(8).0,
            console: Mutex::default(),
            requests: Mutex::default(),
            dialog: Mutex::default(),
            chooser: Mutex::default(),
        }
    }

    /// Associates network rules and the tool-list signal with the owning session.
    pub(super) fn bind(&self, settings: Arc<Settings>, changed: Box<dyn Fn() + Send + Sync>) {
        self.observers
            .get_or_init(|| Observers { settings, changed });
    }

    /// Records a single debugger event, without waiting on a command.
    pub(crate) fn observe(&self, method: &str, params: Value) -> Result<()> {
        match method {
            "WebMCP.toolsAdded" | "WebMCP.toolsRemoved" => {
                {
                    let mut tools = lock(&self.tools);
                    for tool in params["tools"].as_array().into_iter().flatten() {
                        let name = field(tool, "name")?;
                        if method == "WebMCP.toolsAdded" {
                            tools.insert(name.to_owned(), tool.clone());
                        } else if tools
                            .get(name)
                            .is_some_and(|kept| kept["toolId"] == tool["toolId"])
                        {
                            tools.remove(name);
                        }
                    }
                }
                if let Some(session) = self.observers.get() {
                    (session.changed)();
                }
            }
            "WebMCP.toolResponded" => {
                drop(self.replies.send(params));
            }
            "Page.javascriptDialogOpening" => *lock(&self.dialog) = Some(params),
            "Page.javascriptDialogClosed" => *lock(&self.dialog) = None,
            "Page.fileChooserOpened" => *lock(&self.chooser) = Some(params),
            "Page.frameNavigated" if params["frame"].get("parentId").is_none() => {
                *lock(&self.chooser) = None;
                let previous = std::mem::take(&mut *lock(&self.tools));
                if !previous.is_empty()
                    && let Some(session) = self.observers.get()
                {
                    (session.changed)();
                }
                lock(&self.console).clear();
            }
            "Runtime.consoleAPICalled" | "Runtime.exceptionThrown" => {
                let mut console = lock(&self.console);
                if console.len() == RECORD_LIMIT {
                    console.pop_front();
                }
                let level = params["type"].as_str().unwrap_or("error");
                let text = if let Some(args) = params["args"].as_array() {
                    args.iter()
                        .map(|arg| {
                            arg["value"]
                                .as_str()
                                .or_else(|| arg["description"].as_str())
                                .map_or_else(|| arg["value"].to_string(), ToOwned::to_owned)
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                } else {
                    params["exceptionDetails"]["exception"]["description"]
                        .as_str()
                        .unwrap_or("Uncaught exception")
                        .to_owned()
                };
                console.push_back((level.to_owned(), text.chars().take(TEXT_LIMIT).collect()));
            }
            "Network.requestWillBeSent" => {
                let mut requests = lock(&self.requests);
                if requests.len() == RECORD_LIMIT {
                    requests.pop_front();
                }
                let request = &params["request"];
                requests.push_back(Request {
                    id: field(&params, "requestId")?.to_owned(),
                    method: field(request, "method")?.to_owned(),
                    url: field(request, "url")?.chars().take(TEXT_LIMIT).collect(),
                    kind: params["type"].as_str().unwrap_or_default().to_owned(),
                    status: String::new(),
                    response_headers: String::new(),
                    headers: request["headers"]
                        .to_string()
                        .chars()
                        .take(TEXT_LIMIT)
                        .collect(),
                });
            }
            "Network.responseReceived" | "Network.loadingFailed" => {
                let id = field(&params, "requestId")?;
                if let Some(request) = lock(&self.requests)
                    .iter_mut()
                    .rev()
                    .find(|request| request.id == id)
                {
                    request.response_headers = params["response"]["headers"]
                        .to_string()
                        .chars()
                        .take(TEXT_LIMIT)
                        .collect();
                    request.status = if let Some(error) = params["errorText"].as_str() {
                        error.to_owned()
                    } else {
                        format!(
                            "{} {}",
                            params["response"]["status"],
                            params["response"]["statusText"]
                                .as_str()
                                .unwrap_or_default()
                        )
                    };
                }
            }
            "Fetch.requestPaused" => {
                let connection = self.connection.upgrade().ok_or("The page closed.")?;
                let settings = self.observers.get().map(|observers| &observers.settings);
                let (method, parameters) = super::network::answer(settings, &params)?;
                let permit = Arc::clone(&self.paused).try_acquire_owned()?;
                let session = self.session.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(error) = connection.call(Some(&session), method, parameters).await {
                        tracing::warn!(
                            error = error.as_ref(),
                            "Couldn't answer a paused page request"
                        );
                    }
                });
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn has_tool(&self, name: &str) -> bool {
        lock(&self.tools).contains_key(name)
    }

    pub(super) fn tools(&self) -> Vec<Tool> {
        lock(&self.tools)
            .values()
            .filter_map(|entry| {
                let name = entry["name"].as_str()?;
                let schema = entry["inputSchema"]
                    .as_object()
                    .cloned()
                    .unwrap_or_else(|| {
                        serde_json::Map::from_iter([("type".to_owned(), "object".into())])
                    });
                Some(Tool::new(
                    name.to_owned(),
                    entry["description"].as_str()?.to_owned(),
                    Arc::new(schema),
                ))
            })
            .collect()
    }

    pub(super) async fn invoke(&self, page: &Page, name: &str, input: &Value) -> Result<String> {
        let tool = lock(&self.tools)
            .get(name)
            .cloned()
            .ok_or_else(|| format!("Page tool '{name}' is no longer available."))?;
        let mut params = json!({"frameId":tool["frameId"],"input":input});
        if tool["toolId"].is_string() {
            params["toolId"] = tool["toolId"].clone();
        } else {
            params["toolName"] = name.into();
        }
        let mut replies = self.replies.subscribe();
        let invocation = page.send("WebMCP.invokeTool", params).await?;
        let id = field(&invocation, "invocationId")?;
        let cleanup =
            super::Cleanup::new(page, "WebMCP.cancelInvocation", json!({"invocationId":id}));
        loop {
            let reply = replies.recv().await?;
            if reply["invocationId"] != id {
                continue;
            }
            cleanup.complete();
            if reply["status"] != "Completed" {
                return Err(reply["errorText"]
                    .as_str()
                    .unwrap_or("Page tool failed.")
                    .to_owned()
                    .into());
            }
            return Ok(reply["output"]
                .as_str()
                .map_or_else(|| reply["output"].to_string(), ToOwned::to_owned));
        }
    }

    pub(super) fn chooser(&self) -> Result<Value> {
        lock(&self.chooser)
            .take()
            .ok_or_else(|| "No file chooser is open.".into())
    }

    pub(super) fn modal(&self) -> Option<String> {
        if let Some(dialog) = lock(&self.dialog).as_ref() {
            return Some(format!(
                "- {}: {} (browser_handle_dialog)",
                dialog["type"], dialog["message"]
            ));
        }
        lock(&self.chooser)
            .is_some()
            .then(|| "- File chooser (browser_file_upload)".to_owned())
    }

    pub(super) fn messages(&self, level: &str) -> String {
        let severity = |level: &str| match level {
            "error" => 3,
            "warn" | "warning" => 2,
            "debug" => 0,
            _ => 1,
        };
        lock(&self.console)
            .iter()
            .filter(|(kind, _)| severity(kind) >= severity(level))
            .map(|(kind, text)| format!("[{}] {text}", kind.to_uppercase()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(super) fn requests(&self, args: &Value) -> Result<String> {
        let filter = args["filter"].as_str().map(regex::Regex::new).transpose()?;
        Ok(lock(&self.requests)
            .iter()
            .enumerate()
            .filter(|(_, request)| {
                (args["static"] == true
                    || !matches!(
                        request.kind.as_str(),
                        "Image" | "Font" | "Script" | "Stylesheet"
                    ))
                    && filter
                        .as_ref()
                        .is_none_or(|pattern| pattern.is_match(&request.url))
            })
            .map(|(index, request)| {
                format!(
                    "{index}: [{}] {} => {}",
                    request.method, request.url, request.status
                )
            })
            .collect::<Vec<_>>()
            .join("\n"))
    }

    pub(super) async fn request(&self, page: &Page, args: &Value) -> Result<String> {
        let index = usize::try_from(
            args["index"]
                .as_u64()
                .ok_or("Invalid network request index.")?,
        )?;
        let (id, summary) = {
            let requests = lock(&self.requests);
            let request = requests
                .get(index)
                .ok_or("No network request at that index.")?;
            if args["part"] == "response-headers" {
                return Ok(request.response_headers.clone());
            }
            (
                request.id.clone(),
                format!(
                    "{} {}\n{}\n{}",
                    request.method, request.url, request.headers, request.status
                ),
            )
        };
        let (method, key) = match args["part"].as_str() {
            Some("request-body") => ("Network.getRequestPostData", "postData"),
            Some("response-body") => ("Network.getResponseBody", "body"),
            _ => return Ok(summary),
        };
        let reply = page.send(method, json!({"requestId":id})).await?;
        Ok(field(&reply, key)?.to_owned())
    }
}
