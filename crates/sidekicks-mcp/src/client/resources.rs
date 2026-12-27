//! A session reads a provider's resources over its authenticated connection when one is open.
//! For a provider-owned server without a resource method, the daemon opens a separate connection
//! for the read, one program copy per binding at a time.

use std::error::Error;
use std::sync::Arc;

use rmcp::service::ServiceError;
use sidekicks_contracts::session::controls::methods::SessionMcpResource;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::Spawner;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::mcp_server::resources::{
    McpResourceContent, McpResourceTarget, McpServerOpening, McpServerReach,
    read_listed_mcp_resource, read_mcp_resource_content,
};
use sidekicks_std::keyed_lock::KeyHold;
use tokio_util::sync::CancellationToken;

use crate::binding::store::McpBindingKey;
use crate::client::McpClient;
use crate::client::connection::McpServerConnection;
use crate::client::stdio::McpServerSandbox;

/// What a server offers to attach.
#[derive(Clone, Debug, PartialEq)]
pub struct McpServerResources {
    /// Its resources, each as the attachment list shows it.
    pub resources: Vec<SessionMcpResource>,
    /// Whether every page was read; `false` where the page cap stopped the read.
    pub complete: bool,
}

/// Why a server's resources could not be read.
#[derive(Debug, thiserror::Error)]
pub enum McpResourceListError {
    /// The copy did not start, or the connection did not open.
    #[error("the tool server could not be reached")]
    Reach(#[source] Box<dyn Error + Send + Sync>),
    /// A page's request failed.
    #[error("the tool server's resources could not be read")]
    List(#[source] ServiceError),
}

/// Why a server's resource could not be read.
#[derive(Debug, thiserror::Error)]
pub enum McpResourceReadError {
    /// The copy did not start, or the connection did not open.
    #[error("the tool server could not be reached")]
    Reach(#[source] Box<dyn Error + Send + Sync>),
    /// The read's request failed.
    #[error("the tool server's resource could not be read")]
    Read(#[source] ServiceError),
    /// A content the server answered is neither text nor a base64 blob.
    #[error("the tool server answered a resource content that does not read")]
    Unreadable,
}

// A connection made for one resource call, with the hold on its binding's one program copy,
// which is released only once the connection, and the copy with it, is closed.
struct ResourceConnection<'client> {
    connection: Arc<McpServerConnection>,
    shared: bool,
    _copy: Option<KeyHold<'client, McpBindingKey>>,
}

impl McpClient {
    /// Lists a session server's resources. A private connection for this read closes before
    /// the answer returns. A configured connection stays open for the conversation.
    pub async fn list_server_resources(
        &self,
        session_id: SessionId,
        driver: Arc<dyn ProviderDriver>,
        target: McpResourceTarget,
        spawner: &Spawner,
    ) -> Result<McpServerResources, McpResourceListError> {
        let opened = self
            .open_resource_connection(session_id, driver, target, spawner)
            .await
            .map_err(McpResourceListError::Reach)?;
        let listed = opened.connection.list_all_resources().await;
        if !opened.shared {
            opened.connection.close().await;
        }
        let (resources, complete) = listed.map_err(McpResourceListError::List)?;
        Ok(McpServerResources {
            resources: resources
                .iter()
                .filter_map(|resource| {
                    read_listed_mcp_resource(
                        serde_json::to_value(resource).expect("an MCP resource is JSON data"),
                    )
                })
                .collect(),
            complete,
        })
    }

    /// The content the selected server, one of `session_id`'s, answers `resources/read` for `uri`
    /// with, every content in its order, reached as [`Self::list_server_resources`] reaches it,
    /// one copy at a time per binding; `uri` is sent to the server alone and never read here. The
    /// private connection, if any, is closed before this answers. Fails as
    /// [`McpResourceReadError`] says.
    pub async fn read_server_resource(
        &self,
        session_id: SessionId,
        driver: Arc<dyn ProviderDriver>,
        target: McpResourceTarget,
        uri: &str,
        spawner: &Spawner,
        cancel: &CancellationToken,
    ) -> Result<Vec<McpResourceContent>, McpResourceReadError> {
        let interrupted = || {
            McpResourceReadError::Reach(Box::new(std::io::Error::from(
                std::io::ErrorKind::Interrupted,
            )))
        };
        let opened = cancel
            .run_until_cancelled(self.open_resource_connection(session_id, driver, target, spawner))
            .await
            .ok_or_else(interrupted)?
            .map_err(McpResourceReadError::Reach)?;
        // Cancel just the read so a private program still closes under its binding's hold.
        let read = cancel
            .run_until_cancelled(opened.connection.requests.read_resource(uri))
            .await;
        if !opened.shared {
            opened.connection.close().await;
        }
        read.ok_or_else(interrupted)?
            .map_err(McpResourceReadError::Read)?
            .into_iter()
            .map(|content| {
                read_mcp_resource_content(
                    serde_json::to_value(content).expect("an MCP resource content is JSON data"),
                )
                .ok_or(McpResourceReadError::Unreadable)
            })
            .collect()
    }

    // Opens the connection one resource call is made over: a program's copy, waiting for the
    // binding's copy before it starts one, or the server at its address.
    async fn open_resource_connection(
        &self,
        session_id: SessionId,
        driver: Arc<dyn ProviderDriver>,
        target: McpResourceTarget,
        spawner: &Spawner,
    ) -> Result<ResourceConnection<'_>, Box<dyn Error + Send + Sync>> {
        let McpResourceTarget {
            binding,
            reach,
            program,
        } = target;
        if let Some(connection) = self
            .configured_resource(session_id, &binding, &reach)
            .await?
        {
            return Ok(ResourceConnection {
                connection,
                shared: true,
                _copy: None,
            });
        }
        let opening = async {
            let mut scope = self.connection_scope(session_id, binding.server_name().clone());
            let copy = if matches!(reach, McpServerReach::Stdio { .. }) {
                let program =
                    program.ok_or("The provider did not authorize a tool server copy.")?;
                scope.opening = Some(McpServerOpening::Resource(program.current));
                scope.sandbox = program.sandbox.map(|policy| McpServerSandbox {
                    driver,
                    provider: binding.provider().clone(),
                    policy,
                });
                Some(
                    self.resource_copies
                        .acquire(McpBindingKey::of(&binding))
                        .await,
                )
            } else {
                None
            };
            let connection = McpServerConnection::reach(scope, reach, spawner, None).await?;
            Ok(ResourceConnection {
                connection: Arc::new(connection),
                shared: false,
                _copy: copy,
            })
        };
        self.stopping
            .run_until_cancelled(opening)
            .await
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::Interrupted))?
    }
}
