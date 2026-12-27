//! Serve the browser console on the issuer's existing edge. A link's fragment stays on the
//! device: the root answers with the document itself, with no redirect or catch-all route.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::HeaderValue;
use axum::http::header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE};
use axum::response::Response;
use axum::routing::get;
use url::Url;
#[cfg(target_arch = "wasm32")]
use worker::send::{SendFuture, SendWrapper};

use super::router::{ControlPlaneRefusal, RequestId, refuse_method_not_found};
use crate::account::settings::SettingError;

struct Console {
    origin: Result<Url, SettingError>,
    #[cfg(target_arch = "wasm32")]
    env: SendWrapper<worker::Env>,
}

/// The only public entry points of the web build, before the host's normal refusal fallbacks.
pub(super) fn routes(
    origin: Result<Url, SettingError>,
    #[cfg(target_arch = "wasm32")] env: &worker::Env,
) -> Router {
    Router::new()
        .route("/", get(serve))
        .route("/worker.js", get(serve))
        .route("/icon.png", get(serve))
        .route("/assets/{file}", get(serve))
        .with_state(Arc::new(Console {
            origin,
            #[cfg(target_arch = "wasm32")]
            env: SendWrapper::new(env.clone()),
        }))
}

async fn serve(
    State(console): State<Arc<Console>>,
    request: Request,
) -> Result<Response, ControlPlaneRefusal> {
    let Some((file, mime)) = asset(request.uri().path()) else {
        return Err(refuse_method_not_found().await);
    };
    let id = request.extensions().get::<RequestId>();
    let origin = console
        .origin
        .as_ref()
        .map_err(|error| ControlPlaneRefusal::refuse_internal_failure(id, error))?;
    #[cfg(target_arch = "wasm32")]
    let loaded = SendFuture::new(fetch(&console.env, origin, file)).await;
    #[cfg(not(target_arch = "wasm32"))]
    let loaded = open(file).await;
    let Some(mut response) =
        loaded.map_err(|error| ControlPlaneRefusal::refuse_internal_failure(id, &error))?
    else {
        return Err(refuse_method_not_found().await);
    };

    let headers = response.headers_mut();
    let cache = if file.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    headers.insert(CACHE_CONTROL, HeaderValue::from_static(cache));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(mime));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    // Dedicated workers take their policy from their own script response. The main page
    // connects to its own issuer, including on browsers where 'self' doesn't cover WSS.
    let scripts = if file.starts_with("assets/worker-") {
        "'self' 'wasm-unsafe-eval'"
    } else {
        "'self'"
    };
    let host = origin
        .host_str()
        .expect("a validated relying party has a host");
    let policy = format!(
        "default-src 'self'; script-src {scripts}; worker-src 'self'; \
         connect-src 'self' wss://{host}; style-src 'self' 'unsafe-inline'; \
         img-src 'self' data: blob:; media-src 'self' blob:; frame-src 'none'; \
         object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
    );
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_str(&policy)
            .map_err(|error| ControlPlaneRefusal::refuse_internal_failure(id, &error))?,
    );
    Ok(response)
}

// Vite emits a flat directory of content-addressed assets, including the manifest. Accept
// only those file names on the raw path, before any decoding or platform path processing.
fn asset(path: &str) -> Option<(&str, &'static str)> {
    let file = path.strip_prefix('/')?;
    match file {
        "" => Some(("index.html", "text/html; charset=utf-8")),
        "worker.js" => Some((file, "text/javascript; charset=utf-8")),
        "icon.png" => Some((file, "image/png")),
        _ => {
            let (stem, extension) = file.strip_prefix("assets/")?.split_once('.')?;
            let (kind, hash) = stem.split_once('-')?;
            if !matches!(kind, "a" | "e" | "c" | "worker")
                || hash.is_empty()
                || hash.len() > 64
                || !hash
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            {
                return None;
            }
            let mime = match extension {
                "js" => "text/javascript; charset=utf-8",
                "css" => "text/css; charset=utf-8",
                "webmanifest" => "application/manifest+json",
                "woff2" => "font/woff2",
                "wasm" => "application/wasm",
                "svg" => "image/svg+xml",
                "png" => "image/png",
                _ => return None,
            };
            Some((file, mime))
        }
    }
}

#[cfg(target_arch = "wasm32")]
async fn fetch(env: &worker::Env, origin: &Url, file: &str) -> worker::Result<Option<Response>> {
    // The private binding receives just the verified artifact path, no client headers or query.
    let address = format!("{}{file}", origin.as_str());
    let response = env.assets("WEB")?.fetch(address, None).await?;
    match response.status() {
        axum::http::StatusCode::OK => Ok(Some(response.map(Body::new))),
        axum::http::StatusCode::NOT_FOUND => Ok(None),
        status => Err(worker::Error::RustError(format!(
            "Web asset returned {status}"
        ))),
    }
}

#[cfg(not(target_arch = "wasm32"))]
async fn open(file: &str) -> std::io::Result<Option<Response>> {
    use std::path::Path;

    use axum::http::header::CONTENT_LENGTH;
    use sidekicks_platforms::{RegularFileOpen, file_facts_of, open_regular_file};
    use tokio::io::AsyncReadExt as _;
    use tokio_util::io::ReaderStream;

    // Include web/ itself in the no-follow walk. Nothing can resolve into the private volume.
    let path = Path::new("web").join(file);
    let opened = tokio::task::spawn_blocking(move || {
        let file = match open_regular_file(&std::env::current_dir()?, &path)? {
            RegularFileOpen::Opened(file) => file,
            RegularFileOpen::Link | RegularFileOpen::Gone | RegularFileOpen::SpecialFile => {
                return Ok::<_, std::io::Error>(None);
            }
        };
        let facts = file_facts_of(&file)?;
        Ok((facts.link_count == 1).then_some((file, facts.size)))
    })
    .await??;
    let Some((file, length)) = opened else {
        return Ok(None);
    };
    let stream = ReaderStream::new(tokio::fs::File::from_std(file).take(length));
    let mut response = Response::new(Body::from_stream(stream));
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(length));
    Ok(Some(response))
}
