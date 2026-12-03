//! What one of a session's servers offers to attach, read by the daemon itself where its provider
//! lists it to no one: one connection made for the read alone, a second copy of a program server
//! or a connection to a server at an address, `resources/list` read page by page over it, then
//! closed. A program server runs one copy at a time per binding.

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
use sidekicks_provider::driver::mcp_server::resources::{McpServerReach, read_listed_mcp_resource};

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
        let scope = self.connection_scope(session_id, binding.server_name().clone());
        let connection = match reach {
            McpServerReach::Stdio {
                program,
                arguments,
                process_environment,
                server_environment,
                working_folder,
            } => {
                let _copy = self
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
                .await
                .map_err(|error| McpResourceListError::Reach(Box::new(error)))?;
                return list_and_close(&connection).await;
            }
            McpServerReach::Address { address, headers } => {
                let headers = read_headers(headers)?;
                McpServerConnection::connect_http(
                    &address,
                    None,
                    headers,
                    Arc::new(NoAuthorization),
                    None,
                    scope,
                )
                .await
                .map_err(|error| McpResourceListError::Reach(Box::new(error)))?
            }
        };
        list_and_close(&connection).await
    }
}

// Reads every page of `connection`'s resources, then closes it, a copy's process ended with it,
// whether the read passed or failed.
async fn list_and_close(
    connection: &McpServerConnection,
) -> Result<McpServerResources, McpResourceListError> {
    let listed = connection.requests.list_all_resources().await;
    connection.close().await;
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

// The entry's headers as each request carries them; one whose name or value no request can carry
// fails the reach.
fn read_headers(
    headers: Vec<(String, String)>,
) -> Result<HashMap<HeaderName, HeaderValue>, McpResourceListError> {
    headers
        .into_iter()
        .map(|(name, value)| {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| McpResourceListError::Reach(Box::new(error)))?;
            let value = HeaderValue::from_str(&value)
                .map_err(|error| McpResourceListError::Reach(Box::new(error)))?;
            Ok((name, value))
        })
        .collect()
}
