//! The `/` list's tool-server prompts: each working server's prompts for a session, read with
//! `prompts/list` over the connections the client already holds, every server at once so a slow
//! one delays no other, and the listeners told when a server says its prompts changed (rmcp drops
//! its own cached list on that notification too).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rmcp::model::{ContentBlock, GetPromptRequestParams, Prompt, ResourceContents};
use rmcp::service::ServiceError;
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::provider::driver::commands::{
    McpConnectionOrigin, ProviderCommandBinding, ProviderCommandEntry, ProviderPromptArgument,
    ProviderPromptInvocation,
};
use sidekicks_contracts::session::controls::methods::SessionMcpPromptReadRequest;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::{ComposedText, FreeFormText};
use sidekicks_provider::port::server_prompts::{PromptRegistration, ServerPromptPort};
use sidekicks_std::mutex_lock::lock;

use crate::client::McpClient;
use crate::client::connection::McpServerConnection;

/// A listener of one session's prompts.
type PromptListener = Arc<dyn Fn() + Send + Sync>;

/// The listeners of each session's tool-server prompts, by session and their own number.
#[derive(Default)]
pub(crate) struct PromptWatchers {
    listeners: Mutex<HashMap<SessionId, Vec<(u64, PromptListener)>>>,
    next_listener: AtomicU64,
}

impl PromptWatchers {
    /// Tells every listener of `session_id` that a server's prompts changed.
    pub(super) fn notify(&self, session_id: SessionId) {
        let listeners: Vec<PromptListener> =
            lock(&self.listeners)
                .get(&session_id)
                .map_or_default(|listeners| {
                    listeners
                        .iter()
                        .map(|(_, listener)| Arc::clone(listener))
                        .collect()
                });
        for listener in listeners {
            listener();
        }
    }

    fn add(self: &Arc<Self>, session_id: SessionId, on_change: PromptListener) -> u64 {
        let number = self.next_listener.fetch_add(1, Ordering::Relaxed);
        lock(&self.listeners)
            .entry(session_id)
            .or_default()
            .push((number, on_change));
        number
    }

    fn remove(&self, session_id: SessionId, number: u64) {
        let mut listeners = lock(&self.listeners);
        if let Some(session) = listeners.get_mut(&session_id) {
            session.retain(|(kept, _)| *kept != number);
            if session.is_empty() {
                listeners.remove(&session_id);
            }
        }
    }
}

impl McpClient {
    /// Reads all text in one prompt, refusing partial content and missing connections.
    pub async fn read_prompt(
        &self,
        request: SessionMcpPromptReadRequest,
    ) -> Result<ComposedText, Box<dyn std::error::Error + Send + Sync>> {
        let mut params = GetPromptRequestParams::new(request.name.as_str());
        if !request.arguments.as_map().is_empty() {
            params = params.with_arguments(
                request
                    .arguments
                    .into_map()
                    .into_iter()
                    .map(|(name, value)| (name, serde_json::Value::String(value)))
                    .collect(),
            );
        }
        let result = self
            .read_listed(
                request.session_id,
                &request.server_name,
                &request.origin,
                |_| true,
                |requests| async move {
                    let timeout = super::requests::ORDINARY_REQUEST_TIMEOUT;
                    tokio::time::timeout(timeout, requests.peer.get_prompt(params))
                        .await
                        .map_err(|elapsed| {
                            tracing::debug!(
                                error = &elapsed as &(dyn std::error::Error + 'static),
                                "the tool server prompt request timed out"
                            );
                            ServiceError::Timeout { timeout }
                        })?
                },
            )
            .await?;
        let mut blocks = Vec::new();
        for message in result.messages {
            blocks.push(match message.content {
                ContentBlock::Text(content) => content.text,
                ContentBlock::Resource(resource) => {
                    let ResourceContents::TextResourceContents { text, .. } = resource.resource
                    else {
                        return Err("The prompt includes a binary resource".into());
                    };
                    text
                }
                ContentBlock::ResourceLink(resource) => resource.uri,
                ContentBlock::Image(_) | ContentBlock::Audio(_) => {
                    return Err("The prompt contains non-text content".into());
                }
                _ => return Err("The prompt contains unsupported content".into()),
            });
        }
        ComposedText::new(blocks.join("\n\n"))
            .filter(|text| !text.as_str().contains('\0'))
            .ok_or_else(|| "The prompt has no usable text".into())
    }
}

impl ServerPromptPort for McpClient {
    fn read_prompts(
        &self,
        session_id: SessionId,
        binding: ProviderCommandBinding,
        registration: PromptRegistration,
    ) -> BoxFuture<'_, Vec<ProviderCommandEntry>> {
        async move {
            let mut connections = self.session_connections(session_id);
            let expected = Some(&registration.id);
            let belongs = |connection: &Arc<McpServerConnection>| {
                connection
                    .scope
                    .route
                    .as_ref()
                    .is_some_and(|route| route.belongs_to(&registration.producer))
                    && connection.require_registration(expected).is_ok()
            };
            connections.retain(belongs);
            let read = futures::future::join_all(
                connections
                    .iter()
                    .map(|connection| connection.list_all_prompts(expected)),
            )
            .await;
            let mut entries = Vec::new();
            for (connection, prompts) in connections.iter().zip(read) {
                if !belongs(connection) {
                    continue;
                }
                let server = &connection.scope.server_name;
                let origin = McpConnectionOrigin {
                    connection_id: connection.scope.connection_id,
                    registration_id: registration.id.clone(),
                };
                match prompts {
                    Ok(prompts) => entries.extend(
                        prompts
                            .into_iter()
                            .filter_map(|prompt| prompt_entry(prompt, server, &binding, &origin)),
                    ),
                    // The list carries only prompts that exist; the server's failure shows on
                    // its own row, not here.
                    Err(error) => tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        server = server.as_str(),
                        "a tool server's prompts could not be read"
                    ),
                }
            }
            entries
        }
        .boxed()
    }

    fn watch_prompts(
        &self,
        session_id: SessionId,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Box<dyn FnOnce() + Send> {
        let watchers = Arc::clone(&self.prompt_watchers);
        let number = watchers.add(session_id, on_change);
        Box::new(move || watchers.remove(session_id, number))
    }
}

/// One prompt as a `/` list entry naming its server, with the title the server gives and its
/// arguments' names as the hint; `None` for a prompt whose name breaks the entry's bounds, which
/// the list leaves out. A title, description or hint that breaks its bounds is left off alone.
fn prompt_entry(
    prompt: Prompt,
    server: &McpServerName,
    binding: &ProviderCommandBinding,
    origin: &McpConnectionOrigin,
) -> Option<ProviderCommandEntry> {
    let arguments = prompt
        .arguments
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|argument| ProviderPromptArgument {
            name: argument.name.clone(),
            required: argument.required.unwrap_or_default(),
            description: argument.description.clone(),
        })
        .collect();
    let argument_hint = prompt
        .arguments
        .filter(|arguments| !arguments.is_empty())
        .map(|arguments| {
            arguments
                .iter()
                .map(|argument| argument.name.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .and_then(|hint| FreeFormText::new(hint).ok());
    Some(ProviderCommandEntry::Prompt {
        name: FreeFormText::new(prompt.name).ok()?,
        description: prompt
            .description
            .and_then(|description| FreeFormText::new(description).ok()),
        argument_hint,
        scope: None,
        enabled: None,
        binding: binding.clone(),
        server: server.clone(),
        invocation: ProviderPromptInvocation::Read {
            origin: origin.clone(),
            text: None,
        },
        arguments,
        title: prompt.title.and_then(ComposedText::new),
    })
}
