//! Outgoing requests on one connection. The provider bounds the initial call across
//! all input rounds. A task accepted by the server has its own lifetime and each
//! follow-up request has its own timeout. Dropping a pending request cancels it and
//! discards any late reply.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResponse, CancelTaskParams, CancelTaskRequest,
    CancelledNotificationParam, ClientRequest, CustomRequest, GetTaskParams, GetTaskRequest,
    GetTaskResult, ListPromptsRequest, ListResourcesRequest, PaginatedRequestParams, Prompt,
    ProtocolVersion, ReadResourceRequest, ReadResourceRequestParams, RequestId, Resource,
    ResourceContents, ResultType, ServerResult, UpdateTaskParams, UpdateTaskRequest,
};
use rmcp::service::{PeerRequestOptions, ServiceError};
use rmcp::{Peer, RoleClient};
use serde_json::{Map, Value};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_provider::driver::mcp_server::resources::McpToolTimeout;

use crate::client::connection::McpServerConnection;
use crate::client::idle_window::{OpenQuestions, ProgressWatch, ToolCallActivity};
use crate::client::raw_copy::RawReplyCopy;
use crate::client::tasks::McpToolCallError;

/// How long an ordinary request waits for its answer (the TypeScript SDK's default).
pub(super) const ORDINARY_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// The most pages one list is read to, the cap on a server whose list never ends: past it, the
/// list is what the pages read so far hold. rmcp's own list helpers have no such bound.
pub(super) const MAX_LIST_PAGES: usize = 100;

/// The cursors one paged list was read at: a list stops at its last page, at a cursor it was
/// already read at, or at [`MAX_LIST_PAGES`].
#[derive(Default)]
pub(super) struct PageCursors {
    seen: HashSet<String>,
    pages: usize,
    /// Whether the page cap stopped the list before its last page.
    is_capped: bool,
}

/// How long a request may wait for its answer.
#[derive(Clone, Copy, Debug)]
pub(super) enum RequestWait {
    /// The connection's single startup deadline bounds the whole listing.
    Startup,
    /// An ordinary request: 60 s.
    Ordinary,
    /// One round within the initial call. Progress renews only the idle window.
    ToolCall,
    /// A request about a task the server already accepted.
    Task,
    /// A result held open for questions while the task's separate polls continue.
    HeldResult,
}

/// Why a request the client reads raw has no result.
#[derive(Debug, thiserror::Error)]
pub(crate) enum McpRequestError {
    /// The request did not reach the server, or no answer came back in time.
    #[error("the request did not reach the tool server, or it did not answer")]
    Service(#[source] ServiceError),
    /// The server answered with a JSON-RPC error.
    #[error("the tool server refused the request with code {code}")]
    Refused {
        /// The error's code.
        code: i64,
        /// The whole error object as the server sent it: its code, message and any data.
        error: Map<String, Value>,
    },
    /// The server's answer came back without its raw copy.
    #[error("the tool server's answer to {method} was not kept")]
    ReplyNotKept {
        /// The request's method.
        method: String,
    },
    /// The list kept changing before any complete revision could be read.
    #[error("the tool server's listing changed while reading its tools")]
    ListingChanged,
    /// The answer does not read as the result the request asks for, or as a JSON-RPC error.
    #[error("the tool server's answer to {method} does not read as its result")]
    Malformed {
        /// The request's method.
        method: String,
    },
}

/// The requests one connection sends its server, through its peer, its raw copy and its tool
/// calls' idle window and activity.
#[derive(Clone)]
pub(super) struct ServerRequests {
    pub(super) peer: Peer<RoleClient>,
    pub(super) raw: RawReplyCopy,
    pub(super) tool_timeout: McpToolTimeout,
    pub(super) activity: Arc<ToolCallActivity>,
}

/// A request sent and not yet answered: dropped before its answer, it tells the server the request
/// is canceled; dropped at all, it drops the request's raw reply, so a late one is never kept.
struct PendingRequest<'requests> {
    requests: &'requests ServerRequests,
    id: RequestId,
    is_answered: bool,
}

/// A tool round's progress token remains valid if its reply created a task.
struct ServerReply<'requests> {
    answer: Result<ServerResult, ServiceError>,
    raw: Option<Value>,
    progress: Option<ProgressWatch<'requests>>,
}

impl ServerReply<'_> {
    fn into_raw(self, method: &str) -> Result<Map<String, Value>, McpRequestError> {
        match (self.answer, self.raw) {
            (Err(ServiceError::McpError(_)) | Ok(_), Some(reply)) => read_raw_result(method, reply),
            (Err(error), _) => Err(McpRequestError::Service(error)),
            (Ok(_), None) => Err(McpRequestError::ReplyNotKept {
                method: method.to_owned(),
            }),
        }
    }
}

impl PageCursors {
    /// A changed listing starts over with fresh cursors and the original read's remaining pages.
    pub(super) fn restart(&mut self) -> Result<(), McpRequestError> {
        if self.pages >= MAX_LIST_PAGES {
            return Err(McpRequestError::ListingChanged);
        }
        self.seen.clear();
        Ok(())
    }

    /// The cursor to read the page after one whose `nextCursor` is `next` at; `None` once the
    /// list ends, repeats a cursor or reaches the page cap, the last two logged.
    pub(super) fn follow(&mut self, method: &str, next: Option<String>) -> Option<String> {
        self.pages += 1;
        let cursor = next?;
        if self.pages >= MAX_LIST_PAGES {
            self.is_capped = true;
            tracing::warn!(
                method,
                "a tool server's list ran past the page cap; read so far kept"
            );
            return None;
        }
        if !self.seen.insert(cursor.clone()) {
            tracing::warn!(
                method,
                "a tool server's list repeated a cursor; read so far kept"
            );
            return None;
        }
        Some(cursor)
    }

    /// Whether the list was read to its end: false once the page cap stopped it.
    pub(super) fn is_complete(&self) -> bool {
        !self.is_capped
    }
}

impl ServerRequests {
    /// Bound every round and wait before acceptance with one clock. Dropping the
    /// operation at expiry cancels only its pending request.
    pub(super) async fn within_tool_timeout<T>(
        &self,
        questions: &OpenQuestions,
        operation: impl Future<Output = Result<T, McpToolCallError>>,
    ) -> Result<T, McpToolCallError> {
        tokio::select! {
            biased;
            timeout = self.tool_expiration(questions) => {
                Err(McpToolCallError::Service(ServiceError::Timeout { timeout }))
            }
            answer = operation => answer,
        }
    }

    async fn tool_expiration(&self, questions: &OpenQuestions) -> Duration {
        match self.tool_timeout {
            McpToolTimeout::Active(limit) => {
                questions.active_timeout(limit).await;
                limit
            }
            McpToolTimeout::WallClock { limit, .. } => {
                tokio::time::sleep(limit).await;
                limit
            }
        }
    }

    fn request_options(&self, wait: RequestWait) -> PeerRequestOptions {
        match wait {
            RequestWait::Startup | RequestWait::ToolCall | RequestWait::HeldResult => {
                PeerRequestOptions::no_options()
            }
            RequestWait::Ordinary => PeerRequestOptions::with_timeout(ORDINARY_REQUEST_TIMEOUT),
            RequestWait::Task => PeerRequestOptions::with_timeout(match self.tool_timeout {
                McpToolTimeout::Active(limit) => limit,
                McpToolTimeout::WallClock { .. } => ORDINARY_REQUEST_TIMEOUT,
            }),
        }
    }

    /// Keep the raw and typed answers together until the caller selects the decoder.
    async fn send_bounded(
        &self,
        request: ClientRequest,
        wait: RequestWait,
    ) -> Result<ServerReply<'_>, ServiceError> {
        let handle = self
            .peer
            .send_request_with_option(request, self.request_options(wait))
            .await?;
        let mut pending = PendingRequest {
            requests: self,
            id: handle.id.clone(),
            is_answered: false,
        };
        let mut progress = None;
        let answer = match wait {
            RequestWait::ToolCall => {
                let watch =
                    progress.insert(self.activity.watch_progress(handle.progress_token.clone()));
                if let McpToolTimeout::WallClock {
                    idle: Some(idle), ..
                } = self.tool_timeout
                {
                    tokio::select! {
                        answered = handle.await_response() => answered,
                        () = self.activity.idle_out(watch, idle) => {
                            return Err(ServiceError::Timeout { timeout: idle });
                        }
                    }
                } else {
                    handle.await_response().await
                }
            }
            RequestWait::HeldResult => {
                tokio::select! {
                    answered = handle.await_response() => answered,
                    timeout = self.tool_expiration(&self.activity.questions) => {
                        return Err(ServiceError::Timeout { timeout });
                    }
                }
            }
            RequestWait::Startup | RequestWait::Ordinary | RequestWait::Task => {
                handle.await_response().await
            }
        };
        pending.is_answered = true;
        Ok(ServerReply {
            answer,
            raw: self.raw.take(&pending.id),
            progress,
        })
    }

    /// Sends `request` through rmcp's types within `wait`'s bound. Fails as
    /// [`Self::send_bounded`] does, or with the server's error.
    pub(super) async fn send_request(
        &self,
        request: ClientRequest,
        wait: RequestWait,
    ) -> Result<ServerResult, ServiceError> {
        self.send_bounded(request, wait).await?.answer
    }

    /// Sends `method` as the client's own request within `wait`'s bound and reads its result from
    /// the raw copy, never from rmcp's typed result. Fails when it does not reach the server or
    /// come back in time, when the server answers an error, or when the answer was not kept.
    pub(super) async fn send_raw(
        &self,
        method: &str,
        params: Option<Value>,
        wait: RequestWait,
    ) -> Result<Map<String, Value>, McpRequestError> {
        let request = ClientRequest::CustomRequest(CustomRequest::new(method, params));
        self.send_bounded(request, wait)
            .await
            .map_err(McpRequestError::Service)?
            .into_raw(method)
    }

    async fn send_tool_request(
        &self,
        request: ClientRequest,
    ) -> Result<(ServerReply<'_>, ProgressWatch<'_>), ServiceError> {
        let mut reply = self.send_bounded(request, RequestWait::ToolCall).await?;
        if reply.raw.as_ref().is_some_and(is_mixed_tool_reply) {
            return Err(ServiceError::UnexpectedResponse);
        }
        let progress = reply
            .progress
            .take()
            .expect("every tool call watches progress");
        Ok((reply, progress))
    }

    /// Only a task-augmented call can return the legacy nested handle.
    pub(super) async fn call_task_tool(
        &self,
        params: Value,
    ) -> Result<(Map<String, Value>, ProgressWatch<'_>), McpRequestError> {
        let request = ClientRequest::CustomRequest(CustomRequest::new("tools/call", Some(params)));
        let (reply, progress) = self
            .send_tool_request(request)
            .await
            .map_err(McpRequestError::Service)?;
        Ok((reply.into_raw("tools/call")?, progress))
    }

    /// Check the raw shape before using rmcp's typed response. A legacy handle with
    /// `_meta` could otherwise decode as an empty result or trigger another input round.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "rmcp's open result union also includes responses to unrelated requests"
    )]
    pub(super) async fn call_tool_once(
        &self,
        params: CallToolRequestParams,
    ) -> Result<(CallToolResponse, ProgressWatch<'_>), ServiceError> {
        let request = ClientRequest::CallToolRequest(CallToolRequest::new(params));
        let (reply, progress) = self.send_tool_request(request).await?;
        let answer = reply.answer?;
        let raw = reply
            .raw
            .as_ref()
            .and_then(|reply| reply.get("result"))
            .and_then(Value::as_object)
            .ok_or(ServiceError::UnexpectedResponse)?;
        if raw.contains_key("task")
            || (raw.contains_key("taskId") && !matches!(answer, ServerResult::CreateTaskResult(_)))
        {
            return Err(ServiceError::UnexpectedResponse);
        }
        let response = match answer {
            ServerResult::CallToolResult(result) => CallToolResponse::Complete(result),
            ServerResult::InputRequiredResult(input)
                if self
                    .peer
                    .peer_info()
                    .is_some_and(|info| info.protocol_version == ProtocolVersion::V_2026_07_28) =>
            {
                CallToolResponse::InputRequired(input)
            }
            ServerResult::CreateTaskResult(result) => CallToolResponse::Task(result),
            _ => return Err(ServiceError::UnexpectedResponse),
        };
        Ok((response, progress))
    }

    /// A 2026-07-28 task's `tasks/get`. Fails as the request fails.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "rmcp's result union is open, so every other result is named by the wildcard"
    )]
    pub(super) async fn get_task(&self, mcp_task_id: &str) -> Result<GetTaskResult, ServiceError> {
        let request =
            ClientRequest::GetTaskRequest(GetTaskRequest::new(GetTaskParams::new(mcp_task_id)));
        match self.send_request(request, RequestWait::Task).await? {
            ServerResult::GetTaskResult(result)
                if result.result_type.is_complete() && result.task.task.task_id == mcp_task_id =>
            {
                Ok(result)
            }
            _ => Err(ServiceError::UnexpectedResponse),
        }
    }

    /// A 2026-07-28 task's `tasks/update`, carrying answers to its input requests. Fails as the
    /// request fails.
    pub(super) async fn update_task(&self, params: UpdateTaskParams) -> Result<(), ServiceError> {
        let request = ClientRequest::UpdateTaskRequest(UpdateTaskRequest::new(params));
        read_task_ack(&self.send_request(request, RequestWait::Task).await?)
    }

    /// A 2026-07-28 task's `tasks/cancel`. Fails as the request fails.
    pub(super) async fn cancel_v2_task(&self, mcp_task_id: &str) -> Result<(), ServiceError> {
        let request = ClientRequest::CancelTaskRequest(CancelTaskRequest::new(
            CancelTaskParams::new(mcp_task_id),
        ));
        read_task_ack(&self.send_request(request, RequestWait::Task).await?)
    }

    /// The contents the server answers `resources/read` for `uri` with, in its order. Fails as the
    /// request fails, and with [`ServiceError::UnexpectedResponse`] for an answer of another kind.
    pub(super) async fn read_resource(
        &self,
        uri: &str,
    ) -> Result<Vec<ResourceContents>, ServiceError> {
        let request = ClientRequest::ReadResourceRequest(ReadResourceRequest::new(
            ReadResourceRequestParams::new(uri),
        ));
        let ServerResult::ReadResourceResult(read) =
            self.send_request(request, RequestWait::Ordinary).await?
        else {
            return Err(ServiceError::UnexpectedResponse);
        };
        Ok(read.contents)
    }
}

impl McpServerConnection {
    /// Every prompt the server lists, page by page, as [`PageCursors`] bounds the pages. Fails as a
    /// page's request fails.
    pub(super) async fn list_all_prompts(
        &self,
        writer: Option<&RuntimeBindingId>,
    ) -> Result<Vec<Prompt>, ServiceError> {
        let registration = self.registration()?;
        if writer.is_some() && registration.as_ref() != writer {
            return Err(ServiceError::TransportClosed);
        }
        let (prompts, _is_complete) = self
            .list_every_page(
                "prompts/list",
                registration.as_ref(),
                |params| ClientRequest::ListPromptsRequest(ListPromptsRequest::with_param(params)),
                |result| {
                    let ServerResult::ListPromptsResult(page) = result else {
                        return None;
                    };
                    Some((page.prompts, page.next_cursor))
                },
            )
            .await?;
        Ok(prompts)
    }

    /// Every resource the server lists, page by page, as [`PageCursors`] bounds the pages, with
    /// whether the list was read to its end. Fails as a page's request fails.
    pub(super) async fn list_all_resources(
        &self,
        registration: Option<&RuntimeBindingId>,
    ) -> Result<(Vec<Resource>, bool), ServiceError> {
        self.list_every_page(
            "resources/list",
            registration,
            |params| ClientRequest::ListResourcesRequest(ListResourcesRequest::with_param(params)),
            |result| {
                let ServerResult::ListResourcesResult(page) = result else {
                    return None;
                };
                Some((page.resources, page.next_cursor))
            },
        )
        .await
    }

    /// Every item of the paged list `method` names, each page's request made by `request` and
    /// its items and next cursor read by `read`, with whether the list was read to its end. Fails
    /// as a page's request fails, and with [`ServiceError::UnexpectedResponse`] for a page `read`
    /// does not take.
    pub(super) async fn list_every_page<Item>(
        &self,
        method: &str,
        registration: Option<&RuntimeBindingId>,
        request: impl Fn(PaginatedRequestParams) -> ClientRequest,
        read: impl Fn(ServerResult) -> Option<(Vec<Item>, Option<String>)>,
    ) -> Result<(Vec<Item>, bool), ServiceError> {
        let mut items = Vec::new();
        let mut cursors = PageCursors::default();
        let mut cursor = None;
        loop {
            self.check_access(registration, None).await?;
            let params = PaginatedRequestParams::default().with_cursor(cursor);
            let answer = self
                .requests
                .send_request(request(params), RequestWait::Ordinary)
                .await?;
            let (page, next_cursor) = read(answer).ok_or(ServiceError::UnexpectedResponse)?;
            items.extend(page);
            cursor = cursors.follow(method, next_cursor);
            if cursor.is_none() {
                self.check_access(registration, None).await?;
                return Ok((items, cursors.is_complete()));
            }
        }
    }
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        if self.is_answered {
            return;
        }
        self.requests.raw.take(&self.id);
        let peer = self.requests.peer.clone();
        let id = self.id.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let canceled = CancelledNotificationParam::new(
                    Some(id),
                    Some("the client stopped waiting".to_owned()),
                );
                if let Err(error) = peer.notify_cancelled(canceled).await {
                    tracing::debug!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "a tool server was not told a request was canceled"
                    );
                }
            });
        }
    }
}

/// Both revisions must choose one outcome before we follow a handle or send another
/// input round. rmcp can discard fields belonging to another outcome while decoding.
/// Metadata, including an immediate message for the model, is valid on any outcome.
fn is_mixed_tool_reply(reply: &Value) -> bool {
    let Some(result) = reply.get("result").and_then(Value::as_object) else {
        return false;
    };
    if reply.get("error").is_some() {
        return true;
    }
    let kind = result.get("resultType").and_then(Value::as_str);
    let has_task = result.contains_key("task")
        || result.contains_key("taskId")
        || kind == Some(ResultType::TASK.as_str());
    let has_input = result.contains_key("inputRequests")
        || result.contains_key("requestState")
        || kind == Some(ResultType::INPUT_REQUIRED.as_str());
    let has_output = result.contains_key("content")
        || result.contains_key("structuredContent")
        || result.contains_key("isError")
        // Detailed task payloads belong to tasks/get, never to an acceptance.
        || result.contains_key("result")
        || result.contains_key("error")
        || kind == Some(ResultType::COMPLETE.as_str());
    if has_task {
        has_input || has_output
    } else {
        has_input && has_output
    }
}

/// A task request's acknowledgement.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "rmcp's result union is open, so every other result is named by the wildcard"
)]
fn read_task_ack(result: &ServerResult) -> Result<(), ServiceError> {
    match result {
        ServerResult::TaskAckResult(_) | ServerResult::EmptyResult(_) => Ok(()),
        _ => Err(ServiceError::UnexpectedResponse),
    }
}

/// The result of a kept reply, or the server's error; an error object without an integer code is
/// malformed.
fn read_raw_result(method: &str, reply: Value) -> Result<Map<String, Value>, McpRequestError> {
    let Value::Object(mut reply) = reply else {
        return Err(McpRequestError::ReplyNotKept {
            method: method.to_owned(),
        });
    };
    if let Some(error) = reply.remove("error") {
        let (Some(code), Value::Object(error)) = (error.get("code").and_then(Value::as_i64), error)
        else {
            return Err(McpRequestError::Malformed {
                method: method.to_owned(),
            });
        };
        return Err(McpRequestError::Refused { code, error });
    }
    match reply.remove("result") {
        Some(Value::Object(result)) => Ok(result),
        Some(_) | None => Err(McpRequestError::ReplyNotKept {
            method: method.to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use rstest::rstest;
    use serde_json::json;
    use sidekicks_provider::driver::mcp_server::resources::{
        McpResourceContent, read_mcp_resource_content,
    };
    use tokio::time::{Duration, timeout};

    use super::MAX_LIST_PAGES;
    use crate::client::test_server::{
        Reply, method_not_found, open_test_server, test_client, v1_initialize_result,
    };

    // Mutations: in `PageCursors::follow`, leave out the repeated-cursor stop or the page cap,
    // and either list never ends and the test times out. Keeping only the final page loses the
    // first prompt and the task tool.
    #[rstest]
    #[case::a_repeated_cursor(false, 2)]
    #[case::a_list_that_never_ends(true, MAX_LIST_PAGES)]
    #[tokio::test(start_paused = true)]
    async fn a_paged_list_stops_at_a_repeated_cursor_or_the_page_cap_keeping_every_page_read(
        #[case] is_endless: bool,
        #[case] expected_pages: usize,
    ) {
        let (client, _card) = test_client();
        let mut pages: HashMap<String, usize> = HashMap::new();
        let (connection, server) = open_test_server(
            &client,
            Box::new(move |method, _params| {
                let page = pages.entry(method.to_owned()).or_default();
                *page += 1;
                let next_cursor = if is_endless {
                    format!("c{page}")
                } else {
                    "c".to_owned()
                };
                // Only the first page names a task tool; every page names a prompt of its own.
                let tools = if *page == 1 {
                    json!([{
                        "name": "track",
                        "inputSchema": { "type": "object" },
                        "execution": { "taskSupport": "required" },
                    }])
                } else {
                    json!([])
                };
                let prompts = json!([{ "name": format!("prompt-{page}") }]);
                match method {
                    "initialize" => Reply::Answer(json!({ "result": v1_initialize_result() })),
                    "tools/list" => Reply::Answer(
                        json!({ "result": { "tools": tools, "nextCursor": next_cursor } }),
                    ),
                    "prompts/list" => Reply::Answer(
                        json!({ "result": { "prompts": prompts, "nextCursor": next_cursor } }),
                    ),
                    _ => method_not_found(),
                }
            }),
        )
        .await;

        let prompts = timeout(Duration::from_secs(60), connection.list_all_prompts(None))
            .await
            .expect("the prompts list ends")
            .expect("the prompts read");

        assert_eq!(server.requests("tools/list").len(), expected_pages);
        assert_eq!(server.requests("prompts/list").len(), expected_pages);
        assert_eq!(prompts.len(), expected_pages, "every page's prompt is kept");
        assert!(
            connection
                .is_task_tool("track")
                .await
                .expect("the tools are read"),
            "the first page's task tool is kept"
        );
    }

    // Mutation: read the `uri` as a local path in the place of sending it, and the file's bytes
    // come back instead of the server's.
    #[tokio::test]
    async fn a_resource_whose_uri_names_a_local_path_reads_the_servers_bytes_never_the_files() {
        let folder = tempfile::tempdir().expect("a scratch folder");
        let path = folder.path().join("resource.txt");
        std::fs::write(&path, b"the file's bytes").expect("the file is written");
        let uri = format!("file://{}", path.display());
        let answered_uri = uri.clone();
        let (client, _card) = test_client();
        let (connection, server) = open_test_server(
            &client,
            Box::new(move |method, _params| match method {
                "initialize" => Reply::Answer(json!({ "result": v1_initialize_result() })),
                // The server's own bytes, "the server's bytes" in base64.
                "resources/read" => Reply::Answer(json!({ "result": { "contents": [
                    { "uri": answered_uri, "blob": "dGhlIHNlcnZlcidzIGJ5dGVz" },
                ] } })),
                _ => method_not_found(),
            }),
        )
        .await;

        let contents = connection
            .requests
            .read_resource(&uri)
            .await
            .expect("the resource reads");
        let read: Vec<McpResourceContent> = contents
            .into_iter()
            .map(|content| {
                read_mcp_resource_content(serde_json::to_value(content).expect("JSON data"))
                    .expect("the content reads")
            })
            .collect();

        assert_eq!(
            read,
            vec![McpResourceContent::Blob {
                uri: uri.clone(),
                mime_type: None,
                bytes: b"the server's bytes".to_vec(),
            }]
        );
        let sent = server.requests("resources/read");
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0].1["params"]["uri"],
            json!(uri),
            "the uri goes to the server as sent"
        );
    }
}
