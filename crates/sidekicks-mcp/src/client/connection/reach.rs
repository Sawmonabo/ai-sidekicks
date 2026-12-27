//! The transport the driver resolved, held for one read or until the session closes.

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use reqwest::header::{HeaderName, HeaderValue};
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::redaction::sanitize_failure_reason;
use sidekicks_platforms::Spawner;
use sidekicks_provider::driver::mcp_server::resources::McpServerReach;
use sidekicks_provider::driver::mcp_server::status::sandbox_start_failure;
use sidekicks_std::output_tail::NO_OUTPUT;

use super::{McpConnectionError, McpConnectionScope, McpConnectionStart, McpServerConnection};
use crate::client::http::{McpRequestAuthorizer, NoAuthorization};
use crate::client::stdio::{McpServerBaseEnvironment, McpStdioServer};
use crate::sign_in::service::SignInService;

impl McpServerConnection {
    /// A standing connection also registers its stable address digest for task recovery.
    /// Keep the transport handshake out of callers that can reuse an open connection.
    pub(in crate::client) fn reach<'opening>(
        mut scope: McpConnectionScope,
        reach: McpServerReach,
        spawner: &'opening Spawner,
        sign_ins: Option<&'opening SignInService>,
    ) -> BoxFuture<'opening, Result<Self, Box<dyn Error + Send + Sync>>> {
        Box::pin(async move {
            match reach {
                McpServerReach::Stdio {
                    startup_timeout,
                    sandbox_profiles,
                    distribution,
                    program,
                    arguments,
                    process_environment,
                    server_environment,
                    working_folder,
                } => {
                    scope.distribution = distribution.map(|place| (place, spawner.clone()));
                    let sandbox = scope
                        .sandbox
                        .as_ref()
                        .map(|sandbox| sandbox.provider.clone());
                    let server = McpStdioServer {
                        program: PathBuf::from(program),
                        arguments,
                        environment: server_environment,
                        working_folder,
                        startup_timeout,
                    };
                    let connection = Self::start_stdio(
                        spawner,
                        server,
                        McpServerBaseEnvironment::ProviderProcess(&process_environment),
                        scope,
                        sandbox_profiles,
                    )
                    .await
                    .map_err(|error| start_error(sandbox, error))?;
                    Ok(connection)
                }
                McpServerReach::Address {
                    startup_timeout,
                    distribution,
                    address,
                    headers,
                } => {
                    scope.distribution = distribution.map(|place| (place, spawner.clone()));
                    let headers = read_headers(headers)?;
                    let start = McpConnectionStart::http(startup_timeout);
                    let (start, authorizer): (_, Arc<dyn McpRequestAuthorizer>) = match sign_ins {
                        Some(sign_ins) => {
                            let (digest, authorizer) = start
                                .wait_for(sign_ins.connection_authorizer(
                                    &address,
                                    headers.contains_key(&reqwest::header::AUTHORIZATION),
                                ))
                                .await??;
                            (start.at_address(&digest), authorizer)
                        }
                        None => (start, Arc::new(NoAuthorization)),
                    };
                    if let Some(opening) = scope.opening.take() {
                        // Resolving the server's credentials can outlive the caller.
                        start.wait_for(opening.verify()).await??;
                    }
                    let connection =
                        Self::connect_http(&address, headers, authorizer, start, scope).await?;
                    Ok(connection)
                }
            }
        })
    }
}

// Once the helper has started, an initialize or tools failure belongs to the server.
fn start_error(
    sandbox: Option<ProviderId>,
    error: McpConnectionError,
) -> Box<dyn Error + Send + Sync> {
    let Some(provider) = sandbox else {
        return Box::new(error);
    };
    let (cause, tail) = if let McpConnectionError::ProcessFailedStart { cause, exit } = &error {
        let tail = match &**exit {
            ProcessExit::Code(end) => end.output_tail.as_str(),
            ProcessExit::Signal(end) => end.output_tail.as_str(),
            ProcessExit::Silent(end) => end.output_tail.as_str(),
        };
        (&**cause, tail)
    } else {
        (&error, NO_OUTPUT)
    };
    let McpConnectionError::Start(launch) = cause else {
        return Box::new(error);
    };
    let failure = launch.to_string();
    let detail = sanitize_failure_reason(
        if tail == NO_OUTPUT { &failure } else { tail },
        PROVIDER_FAILURE_DETAIL_MAX_LEN,
    );
    DomainError::new(
        sandbox_start_failure(&detail),
        RefusalCode::WorkflowSandboxUnavailable,
    )
    .with_detail(json!({"provider": provider, "detail": detail}))
    .into()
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
