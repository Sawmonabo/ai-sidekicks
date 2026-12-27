//! The optional terminal client uses HTTP on a second private local endpoint. Every request
//! needs the daemon token and the connecting process must pass the local socket's caller check.

use std::fmt::Display;
use std::sync::Arc;
use std::time::Duration;

use axum::body::to_bytes;
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use sidekicks_agent::tools::group::AgentTool;
use sidekicks_contracts::machine::settings::MachineSettings;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::wire::attachment::{ReceivedError, parse_received};
use sidekicks_ipc::registry::{MethodRegistryBuilder, RegistrationError};
use sidekicks_platforms::{ProcessRecord, Spawner};
use sidekicks_provider::bearer_token::BearerToken;
use sidekicks_provider::callback_tools::host::CallbackToolHost;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_session::directory::list_feed::SessionListFeed;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::events::session::followers::SessionEventFollowers;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tokio::time::timeout;

mod overview;
mod peer;
mod socket;
mod tools;
mod wsl;

pub(crate) use peer::verify_arrival;
pub(crate) use socket::serve;
pub(crate) use wsl::{GuestBridge, Request as GuestRequest};

const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const CONNECTION_DEADLINE: Duration = Duration::from_secs(30);

type Reply = Result<Response, Failure>;

/// The same tools, registrations and provider decisions used by hosted sessions.
pub(crate) struct ToolSources {
    /// Resolves the caller's provider to its registered driver.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// Handles terminal tool calls through the same callbacks as hosted sessions.
    pub(crate) host: Arc<CallbackToolHost>,
    /// Session tools registered for the current daemon.
    pub(crate) offered: &'static [AgentTool],
}

/// Reads and tools shared between the local and distribution endpoints.
pub(crate) struct Bridge {
    /// RPC has a recovery gate. Direct HTTP tool calls wait for the startup pass here.
    pub(crate) http_ready: watch::Sender<bool>,
    spawner: Spawner,
    overview: Arc<overview::Overview>,
    tools: tools::Tools,
}

#[derive(Clone, PartialEq, Eq)]
struct Caller {
    process: ProcessRecord,
    place: Option<WslPlace>,
}

struct Failure(StatusCode, String);

impl Bridge {
    /// Registers the local IPC reads and builds the HTTP handlers over the same sources.
    pub(crate) fn register(
        registry: &mut MethodRegistryBuilder,
        spawner: &Spawner,
        reads: Arc<DatabaseReadPool>,
        list: Arc<SessionListFeed>,
        followers: Arc<SessionEventFollowers>,
        settings: watch::Receiver<MachineSettings>,
        tools: ToolSources,
    ) -> Result<Arc<Self>, RegistrationError> {
        wsl::register_start(registry, spawner)?;
        let overview =
            overview::Overview::register(registry, Arc::clone(&reads), list, followers, settings)?;
        Ok(Arc::new(Self {
            http_ready: watch::Sender::new(false),
            spawner: spawner.clone(),
            overview,
            tools: tools::Tools::new(
                spawner.clone(),
                reads,
                tools.providers,
                tools.host,
                tools.offered,
            ),
        }))
    }

    async fn connection(
        self: Arc<Self>,
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        caller: Option<Caller>,
        token: Arc<BearerToken>,
    ) {
        // Each request opens a fresh connection, with its own pinned process and deadline.
        let mut ready = self.http_ready.subscribe();
        let router: Router = Router::new().fallback(move |request: Request| {
            Arc::clone(&self).answer(request, caller.clone(), Arc::clone(&token))
        });
        let connection = http1::Builder::new()
            .keep_alive(false)
            .serve_connection(TokioIo::new(stream), TowerToHyperService::new(router));
        let serve = async {
            if ready.wait_for(|ready| *ready).await.is_err() {
                return Ok(());
            }
            connection.await
        };
        match timeout(CONNECTION_DEADLINE, serve).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::debug!(%error, "the terminal connection closed"),
            Err(elapsed) => tracing::warn!(%elapsed, "a terminal request timed out"),
        }
    }

    async fn answer(
        self: Arc<Self>,
        request: Request,
        caller: Option<Caller>,
        token: Arc<BearerToken>,
    ) -> Reply {
        let caller = caller.ok_or_else(Failure::forbidden)?;
        let (parts, body) = request.into_parts();
        let values = parts.headers.get_all(header::AUTHORIZATION);
        let mut authorization = values.iter();
        if !token.admits(authorization.next().map(header::HeaderValue::as_bytes))
            || authorization.next().is_some()
        {
            return Err(Failure(
                StatusCode::UNAUTHORIZED,
                "auth.token.invalid".into(),
            ));
        }
        if parts.method != Method::POST {
            return Err(Failure(
                StatusCode::METHOD_NOT_ALLOWED,
                "Expected POST.".into(),
            ));
        }
        let bytes = to_bytes(body, MAX_BODY_BYTES)
            .await
            .map_err(|error| Failure(StatusCode::PAYLOAD_TOO_LARGE, error.to_string()))?;
        match parts.uri.path() {
            "/session.overview.read" => {
                let request = parse_received(&bytes, Vec::new())?;
                let response = self.overview.read(request).await.map_err(internal)?;
                Ok(Json(response).into_response())
            }
            "/session.start" => {
                self.tools
                    .start(caller, parse_received(&bytes, Vec::new())?)
                    .await
            }
            "/session.receive" => {
                peer::receive(&parse_received(&bytes, Vec::new())?);
                Ok(Json(serde_json::json!({})).into_response())
            }
            "/tool.run" => {
                self.tools
                    .run(caller, parse_received(&bytes, Vec::new())?)
                    .await
            }
            "/tool.wait" => {
                self.tools
                    .wait(&caller, parse_received(&bytes, Vec::new())?)
                    .await
            }
            _ => Err(Failure(
                StatusCode::NOT_FOUND,
                "Unknown terminal request.".into(),
            )),
        }
    }
}

impl Failure {
    fn forbidden() -> Self {
        Self(StatusCode::FORBIDDEN, "auth.callerRefused".into())
    }
}

impl From<ReceivedError> for Failure {
    fn from(error: ReceivedError) -> Self {
        Self(StatusCode::BAD_REQUEST, error.to_string())
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

fn internal(error: impl Display) -> Failure {
    tracing::error!(%error, "the terminal request failed");
    Failure(
        StatusCode::INTERNAL_SERVER_ERROR,
        "The terminal request failed.".into(),
    )
}
