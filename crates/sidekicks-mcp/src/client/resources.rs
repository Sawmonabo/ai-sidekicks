//! A session reads a provider's resources over its authenticated connection when one is open.
//! For a provider-owned server without a resource method, the daemon opens a separate connection
//! for the read, one program copy per binding at a time.

use std::error::Error;
use std::sync::Arc;

use rmcp::service::ServiceError;
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::provider::driver::commands::McpConnectionOrigin;
use sidekicks_contracts::session::controls::methods::SessionMcpResource;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::Spawner;
use sidekicks_provider::driver::mcp_server::resources::{
    McpResourceAccess, McpResourceContent, McpResourceTarget, McpServerOpening, McpServerReach,
    read_listed_mcp_resource, read_mcp_resource_content,
};
use sidekicks_std::keyed_lock::KeyHold;
use tokio_util::sync::CancellationToken;

use crate::binding::store::McpBindingKey;
use crate::client::McpClient;
use crate::client::connection::McpServerConnection;

/// What a server offers to attach.
#[derive(Clone, Debug, PartialEq)]
pub struct McpServerResources {
    /// Its resources, each as the attachment list shows it.
    pub resources: Vec<SessionMcpResource>,
    /// Whether every page was read; `false` where the page cap stopped the read.
    pub complete: bool,
}

/// Where the attachment picker obtained this resource.
pub struct McpResourceSelection<'a> {
    /// The name shown in the picker, including any plugin's prefix.
    pub server: &'a McpServerName,
    /// The registration that supplied the selected URI.
    pub origin: &'a McpConnectionOrigin,
    /// The driver's current admission for the read.
    pub target: Box<McpResourceTarget>,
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
    origin: McpConnectionOrigin,
    _copy: Option<KeyHold<'client, McpBindingKey>>,
}

impl McpClient {
    /// Lists a session server's resources. A private connection for this read closes before
    /// the answer returns. A configured connection stays open for the conversation.
    pub async fn list_server_resources(
        &self,
        session_id: SessionId,
        target: McpResourceTarget,
        spawner: &Spawner,
    ) -> Result<McpServerResources, McpResourceListError> {
        let opened = self
            .open_resource_connection(session_id, target, spawner)
            .await
            .map_err(McpResourceListError::Reach)?;
        let listed = opened
            .connection
            .list_all_resources(Some(&opened.origin.registration_id))
            .await;
        if opened.connection.scope.opening.is_some() {
            opened.connection.close().await;
        }
        let (resources, complete) = listed.map_err(McpResourceListError::List)?;
        Ok(McpServerResources {
            resources: resources
                .iter()
                .filter_map(|resource| {
                    let mut listed = read_listed_mcp_resource(
                        serde_json::to_value(resource).expect("an MCP resource is JSON data"),
                    )?;
                    listed.origin = Some(opened.origin.clone());
                    Some(listed)
                })
                .collect(),
            complete,
        })
    }

    /// Read this URI on the connection that listed it or on one authorized private copy.
    /// The URI is only ever sent to the server. Private copies close before the reply.
    pub async fn read_server_resource(
        &self,
        session_id: SessionId,
        selection: McpResourceSelection<'_>,
        uri: &str,
        spawner: &Spawner,
        cancel: &CancellationToken,
    ) -> Result<Vec<McpResourceContent>, McpResourceReadError> {
        let interrupted = || {
            McpResourceReadError::Reach(Box::new(std::io::Error::from(
                std::io::ErrorKind::Interrupted,
            )))
        };
        let McpResourceSelection {
            server,
            origin,
            target,
        } = selection;
        let read = match &target.access {
            McpResourceAccess::Shared(grant) => {
                cancel
                    .run_until_cancelled(self.read_listed(
                        session_id,
                        server,
                        origin,
                        |registration| {
                            registration.in_process_caller.is_some() && grant.matches(registration)
                        },
                        |requests| async move { requests.read_resource(uri).await },
                    ))
                    .await
            }
            McpResourceAccess::Private(grant) => {
                if grant.origin != *origin {
                    return Err(McpResourceReadError::Read(ServiceError::TransportClosed));
                }
                let opened = cancel
                    .run_until_cancelled(
                        self.open_resource_connection(session_id, *target, spawner),
                    )
                    .await
                    .ok_or_else(interrupted)?
                    .map_err(McpResourceReadError::Reach)?;
                // Close under the binding's hold even after cancellation.
                let read = cancel
                    .run_until_cancelled(async {
                        opened
                            .connection
                            .require_registration(Some(&origin.registration_id))?;
                        let reply = opened.connection.requests.read_resource(uri).await?;
                        opened
                            .connection
                            .require_registration(Some(&origin.registration_id))?;
                        Ok(reply)
                    })
                    .await;
                opened.connection.close().await;
                read
            }
        };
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
        target: McpResourceTarget,
        spawner: &Spawner,
    ) -> Result<ResourceConnection<'_>, Box<dyn Error + Send + Sync>> {
        let McpResourceTarget {
            binding,
            reach,
            access,
        } = target;
        let grant = match access {
            McpResourceAccess::Shared(grant) => {
                let connection = self
                    .configured_resource(session_id, &binding, &reach, &grant)
                    .await?;
                let origin = McpConnectionOrigin {
                    connection_id: connection.scope.connection_id,
                    registration_id: connection
                        .registration()?
                        .ok_or(ServiceError::TransportClosed)?,
                };
                return Ok(ResourceConnection {
                    connection,
                    origin,
                    _copy: None,
                });
            }
            McpResourceAccess::Private(grant) => grant,
        };
        let opening = async {
            let mut scope = self.connection_scope(session_id, binding.server_name().clone());
            let origin = grant.origin.clone();
            scope.opening_registration = Some(origin.registration_id.clone());
            scope.opening = Some(McpServerOpening::Resource(grant));
            let copy = if matches!(reach, McpServerReach::Stdio { .. }) {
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
                origin,
                _copy: copy,
            })
        };
        self.stopping
            .run_until_cancelled(opening)
            .await
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::Interrupted))?
    }
}
