//! The model endpoint a calibration run's Codex talks to: a loopback stand-in for the Responses
//! API that answers every request with one short finished reply, so a measured turn spends no
//! tokens and needs no account.

use std::future::IntoFuture;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};

use crate::service::supervisor::CodexService;
use axum::Router;
use axum::http::header::CONTENT_TYPE;
use axum::routing::post;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_provider::wsl::Request;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::{CancellationToken, DropGuard};

/// The path Codex posts a model request to, under the base address it is given.
const RESPONSES_PATH: &str = "/v1/responses";

/// One finished reply as the Responses API streams it: its start, its one message and its end
/// with the request's usage.
const FINISHED_REPLY: &str = concat!(
    "event: response.created\n",
    r#"data: {"type":"response.created","response":{"id":"resp_calibration"}}"#,
    "\n\n",
    "event: response.output_item.done\n",
    r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"message","#,
    r#""role":"assistant","id":"msg_calibration","content":[{"type":"output_text","text":"ok","#,
    r#""annotations":[]}]}}"#,
    "\n\n",
    "event: response.completed\n",
    r#"data: {"type":"response.completed","response":{"id":"resp_calibration","#,
    r#""usage":{"input_tokens":1,"input_tokens_details":{"cached_tokens":0},"output_tokens":1,"#,
    r#""output_tokens_details":{"reasoning_tokens":0},"total_tokens":2}}}"#,
    "\n\n",
);

/// A running stand-in: the base address Codex's provider entry names, and the task serving it,
/// which shuts down once the stand-in stops or is dropped.
pub(super) struct ModelEndpointStandIn {
    /// The base address, `http://127.0.0.1:<port>/v1`.
    pub(super) base_url: String,
    stop: DropGuard,
    serving: JoinHandle<io::Result<()>>,
}

/// Owns the fixed local reply endpoint for as long as the private stream is held.
/// The stand-in has no credentials, upstream connection or caller-supplied address.
pub(crate) fn serve_endpoint(
    mut stream: WslStream,
) -> futures::future::BoxFuture<'static, io::Result<()>> {
    Box::pin(async move {
        let endpoint = ModelEndpointStandIn::start().await?;
        stream.reply(&endpoint.base_url).await?;
        stream.read_reply::<()>().await?;
        endpoint.stop().await?;
        stream.reply(&()).await
    })
}

impl ModelEndpointStandIn {
    /// Opens the reply endpoint in the same network namespace as the measured build.
    pub(super) async fn for_service(service: &CodexService) -> io::Result<Self> {
        let dependencies = service.dependencies();
        let Some(guest) = &dependencies.guest else {
            return Self::start().await;
        };
        let mut stream = wsl::open(
            &dependencies.spawner,
            &guest.place,
            &Request::Calibration {
                provider: crate::DESCRIPTOR.provider_id(),
            },
        )
        .await?;
        let base_url = stream.read_reply().await?;
        let stop = CancellationToken::new();
        let stopped = stop.clone().cancelled_owned();
        let serving = tokio::spawn(async move {
            stopped.await;
            stream.reply(&()).await?;
            stream.read_reply::<()>().await
        });
        Ok(Self {
            base_url,
            stop: stop.drop_guard(),
            serving,
        })
    }

    /// Starts the stand-in on a free loopback port. Fails when no port could be bound.
    async fn start() -> io::Result<Self> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
        let port = listener.local_addr()?.port();
        let stop = CancellationToken::new();
        let router = Router::new().route(
            RESPONSES_PATH,
            post(|| async { ([(CONTENT_TYPE, "text/event-stream")], FINISHED_REPLY) }),
        );
        let serving = tokio::spawn(
            axum::serve(listener, router)
                .with_graceful_shutdown(stop.clone().cancelled_owned())
                .into_future(),
        );
        Ok(Self {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            stop: stop.drop_guard(),
            serving,
        })
    }

    /// Stops the stand-in and waits for its task. Fails when serving failed.
    pub(super) async fn stop(self) -> io::Result<()> {
        drop(self.stop);
        self.serving.await.map_err(io::Error::other)?
    }
}
