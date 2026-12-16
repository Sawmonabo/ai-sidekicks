//! The transport the driver resolved, held for one read or until the session closes.

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use reqwest::header::{HeaderName, HeaderValue};
use sidekicks_platforms::Spawner;
use sidekicks_provider::driver::mcp_server::resources::McpServerReach;

use super::{McpConnectionScope, McpServerConnection};
use crate::client::http::{McpRequestAuthorizer, NoAuthorization};
use crate::client::stdio::{McpServerBaseEnvironment, McpStdioServer};
use crate::sign_in::service::SignInService;

impl McpServerConnection {
    /// A standing connection also registers its stable address digest for task recovery.
    pub(in crate::client) async fn reach(
        mut scope: McpConnectionScope,
        reach: McpServerReach,
        spawner: &Spawner,
        sign_ins: Option<&SignInService>,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        match reach {
            McpServerReach::Stdio {
                distribution,
                program,
                arguments,
                process_environment,
                server_environment,
                working_folder,
            } => {
                scope.distribution = distribution.map(|place| (place, spawner.clone()));
                let server = McpStdioServer {
                    program: PathBuf::from(program),
                    arguments,
                    environment: server_environment,
                    working_folder,
                    startup_timeout: None,
                };
                let connection = Self::start_stdio(
                    spawner,
                    server,
                    McpServerBaseEnvironment::ProviderProcess(&process_environment),
                    scope,
                )
                .await?;
                Ok(connection)
            }
            McpServerReach::Address {
                distribution,
                address,
                headers,
            } => {
                scope.distribution = distribution.map(|place| (place, spawner.clone()));
                let headers = read_headers(headers)?;
                let (digest, authorizer): (_, Arc<dyn McpRequestAuthorizer>) = match sign_ins {
                    Some(sign_ins) => {
                        let (digest, authorizer) = sign_ins
                            .connection_authorizer(
                                &address,
                                headers.contains_key(&reqwest::header::AUTHORIZATION),
                            )
                            .await?;
                        (Some(digest), authorizer)
                    }
                    None => (None, Arc::new(NoAuthorization)),
                };
                let connection =
                    Self::connect_http(&address, digest.as_ref(), headers, authorizer, None, scope)
                        .await?;
                Ok(connection)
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
            let mut value = HeaderValue::from_str(&value)?;
            value.set_sensitive(true);
            Ok((name, value))
        })
        .collect()
}
