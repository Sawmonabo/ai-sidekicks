//! The transport the driver resolved, held for one read or until the session closes.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use reqwest::header::{HeaderName, HeaderValue};
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::redaction::sanitize_failure_reason;
use sidekicks_platforms::Spawner;
use sidekicks_provider::driver::mcp_server::resources::{McpServerOpening, McpServerReach};
use sidekicks_provider::driver::mcp_server::status::sandbox_start_failure;
use sidekicks_std::output_tail::NO_OUTPUT;

use super::{McpConnectionError, McpConnectionScope, McpConnectionStart, McpServerConnection};
use crate::client::http::{McpRequestAuthorizer, NoAuthorization};
use crate::client::stdio::{McpStdioServer, process_output};
use crate::sign_in::authorizer::SignInAuthorizationError;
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
                    tool_timeout,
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
                    };
                    let connection = Self::start_stdio(
                        spawner,
                        McpConnectionStart::stdio(startup_timeout, tool_timeout, None),
                        server,
                        process_environment,
                        scope,
                        sandbox_profiles,
                    )
                    .await
                    .map_err(|error| start_error(sandbox, error))?;
                    Ok(connection)
                }
                McpServerReach::Address {
                    startup_timeout,
                    tool_timeout,
                    distribution,
                    address,
                    requires_sign_in,
                    headers,
                } => {
                    scope.distribution = distribution.map(|place| (place, spawner.clone()));
                    let headers = read_headers(headers)?;
                    let start = McpConnectionStart::http(startup_timeout, tool_timeout);
                    let (start, authorizer): (_, Arc<dyn McpRequestAuthorizer>) = match sign_ins {
                        Some(sign_ins) => {
                            let authorization = start
                                .wait_for(sign_ins.connection_authorizer(
                                    &address,
                                    headers.contains_key(&reqwest::header::AUTHORIZATION),
                                ))
                                .await??;
                            scope.sign_in = authorization.sign_in;
                            let mut start = start.at_address(&authorization.digest);
                            let grant = scope.task_grant(&headers);
                            start
                                .endpoint
                                .as_mut()
                                .expect("an HTTP endpoint")
                                .bind_grant(authorization.key.task_grant(&grant));
                            (start, authorization.authorizer)
                        }
                        None => (start, Arc::new(NoAuthorization)),
                    };
                    if requires_sign_in
                        && scope
                            .sign_in
                            .as_ref()
                            .is_none_or(|identity| identity.grant.is_none())
                    {
                        return Err(SignInAuthorizationError::SignInRequired.into());
                    }
                    if let Some(opening) = scope.launch_grant() {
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

impl McpConnectionScope {
    /// Keep a private grant through the reply. A hook only owns the initial launch.
    pub(in crate::client) fn launch_grant(&mut self) -> Option<McpServerOpening> {
        match &self.opening {
            Some(McpServerOpening::Resource(_)) => self.opening.clone(),
            Some(McpServerOpening::Hook(_)) | None => self.opening.take(),
        }
    }

    // Bind the accepted handle to its actual caller, transport and grant. Hash the
    // effective headers in stable order without recording or logging their values.
    fn task_grant(&self, headers: &HashMap<HeaderName, HeaderValue>) -> blake3::Hash {
        let route = self.route.as_ref().and_then(|route| route.task_grant);
        let workflow = self.workflow.as_ref().map(|grant| {
            (
                grant.server.launch_digest.as_bytes(),
                &grant.server.account,
                grant
                    .server
                    .entry_revision
                    .as_ref()
                    .map(blake3::Hash::as_bytes),
            )
        });
        // If no stable authority was available, the task is confined to this transport.
        let local = (route.is_none() && workflow.is_none()).then_some(self.connection_id);
        let mut hash = blake3::Hasher::new();
        let ordered: BTreeMap<_, _> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_bytes()))
            .collect();
        serde_json::to_writer(
            &mut hash,
            &(
                self.session_id,
                &self.server_name,
                &self.binding,
                self.distribution.as_ref().map(|(place, _)| place),
                route.as_ref().map(blake3::Hash::as_bytes),
                workflow,
                local,
                self.sign_in.as_ref().and_then(|identity| identity.grant),
                ordered,
            ),
        )
        .expect("task grant fields serialize");
        hash.finalize()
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
        (&**cause, process_output(exit))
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
