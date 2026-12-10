//! What one of a session's servers offers to attach, and one resource's content, read by the
//! daemon itself where its provider lists and reads them to no one: one connection made for the
//! call alone, a second copy of a program server or a connection to a server at an address,
//! `resources/list` read page by page or `resources/read` sent over it, then closed. A program
//! server runs one copy at a time per binding.

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use reqwest::header::{HeaderName, HeaderValue};
use rmcp::service::ServiceError;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::session::controls::methods::SessionMcpResource;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::Spawner;
use sidekicks_provider::driver::mcp_server::resources::{
    McpResourceContent, McpServerReach, read_listed_mcp_resource, read_mcp_resource_content,
};
use sidekicks_std::keyed_lock::KeyHold;

use crate::binding::store::McpBindingKey;
use crate::client::McpClient;
use crate::client::connection::McpServerConnection;
use crate::client::http::NoAuthorization;
use crate::client::stdio::{McpServerBaseEnvironment, McpStdioServer};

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
    connection: McpServerConnection,
    _copy: Option<KeyHold<'client, McpBindingKey>>,
}

impl McpClient {
    /// The resources of `binding`'s server, one of `session_id`'s, reached as `reach` says: a
    /// program started on `spawner` as a copy in its provider process's environment, one at a time
    /// per binding, or the server at its address with no sign-in, the read recording no task, so
    /// it takes no address key; the connection is closed, and a copy ended, before this answers.
    /// Fails as [`McpResourceListError`] says.
    pub async fn list_server_resources(
        &self,
        session_id: SessionId,
        binding: &McpServerBindingRef,
        reach: McpServerReach,
        spawner: &Spawner,
    ) -> Result<McpServerResources, McpResourceListError> {
        let opened = self
            .open_resource_connection(session_id, binding, reach, spawner)
            .await
            .map_err(McpResourceListError::Reach)?;
        let listed = opened.connection.requests.list_all_resources().await;
        opened.connection.close().await;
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

    /// The content `binding`'s server, one of `session_id`'s, answers `resources/read` for `uri`
    /// with, every content in its order, reached as [`Self::list_server_resources`] reaches it,
    /// one copy at a time per binding; `uri` is sent to the server alone and never read here. The
    /// connection is closed, and a copy ended, before this answers. Fails as
    /// [`McpResourceReadError`] says.
    pub async fn read_server_resource(
        &self,
        session_id: SessionId,
        binding: &McpServerBindingRef,
        reach: McpServerReach,
        uri: &str,
        spawner: &Spawner,
    ) -> Result<Vec<McpResourceContent>, McpResourceReadError> {
        let opened = self
            .open_resource_connection(session_id, binding, reach, spawner)
            .await
            .map_err(McpResourceReadError::Reach)?;
        let read = opened.connection.requests.read_resource(uri).await;
        opened.connection.close().await;
        read.map_err(McpResourceReadError::Read)?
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
        binding: &McpServerBindingRef,
        reach: McpServerReach,
        spawner: &Spawner,
    ) -> Result<ResourceConnection<'_>, Box<dyn Error + Send + Sync>> {
        let scope = self.connection_scope(session_id, binding.server_name().clone());
        match reach {
            McpServerReach::Stdio {
                program,
                arguments,
                process_environment,
                server_environment,
                working_folder,
            } => {
                let copy = self
                    .resource_copies
                    .acquire(McpBindingKey::of(binding))
                    .await;
                let server = McpStdioServer {
                    program: PathBuf::from(program),
                    arguments,
                    environment: server_environment,
                    working_folder,
                    startup_timeout: None,
                };
                let connection = McpServerConnection::start_stdio(
                    spawner,
                    server,
                    McpServerBaseEnvironment::ProviderProcess(&process_environment),
                    scope,
                )
                .await?;
                Ok(ResourceConnection {
                    connection,
                    _copy: Some(copy),
                })
            }
            McpServerReach::Address { address, headers } => {
                let connection = McpServerConnection::connect_http(
                    &address,
                    None,
                    read_headers(headers)?,
                    Arc::new(NoAuthorization),
                    None,
                    scope,
                )
                .await?;
                Ok(ResourceConnection {
                    connection,
                    _copy: None,
                })
            }
        }
    }
}

// The entry's headers as each request carries them; one whose name or value no request can carry
// fails the reach.
fn read_headers(
    headers: Vec<(String, String)>,
) -> Result<HashMap<HeaderName, HeaderValue>, Box<dyn Error + Send + Sync>> {
    headers
        .into_iter()
        .map(|(name, value)| -> Result<_, Box<dyn Error + Send + Sync>> {
            let name = HeaderName::from_bytes(name.as_bytes())?;
            let value = HeaderValue::from_str(&value)?;
            Ok((name, value))
        })
        .collect()
}
