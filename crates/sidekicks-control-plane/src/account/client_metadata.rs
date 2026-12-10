//! The client metadata documents the service offers as its `client_id` to a tool server that has
//! no dynamic registration: one for the shared loopback callback, and one for each callback that
//! carries a server's id. They read no store, so the Worker serves them without the account object.

use std::sync::Arc;

use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, State};
use axum::http::HeaderValue;
use axum::http::header::CACHE_CONTROL;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use sidekicks_contracts::mcp::client_document::{
    CLIENT_NAME, SHARED_CALLBACK_PATH, client_document_path, is_callback_id,
};
use url::Url;

use crate::account::settings::SettingError;
use crate::server::router::{ControlPlaneRefusal, RequestId, refuse_method_not_found};

/// The service's loopback callback origin with no port, since a loopback redirect is matched on
/// any port (RFC 8252 §7.3).
const LOOPBACK_CALLBACK_ORIGIN: &str = "http://127.0.0.1";

/// How long a tool server may keep a document: it changes only with the deployment's host.
const DOCUMENT_CACHE_CONTROL: &str = "public, max-age=300";

/// The control plane's own origin, as text with no trailing slash, or why it did not read.
type DocumentOrigin = Result<Arc<str>, Arc<SettingError>>;

/// Builds the routes that serve both documents under `origin`, the control plane's own origin, or
/// fail them with the logged 500 when it did not read.
pub(crate) fn build_client_metadata_router(origin: Result<Url, SettingError>) -> Router {
    let origin: DocumentOrigin = origin
        .map(|origin| Arc::from(origin.origin().ascii_serialization()))
        .map_err(Arc::new);
    Router::new()
        .route(&client_document_path(None), get(serve_shared_document))
        .route(
            &client_document_path(Some("{id}")),
            get(serve_server_document),
        )
        .with_state(origin)
}

async fn serve_shared_document(
    State(origin): State<DocumentOrigin>,
    request_id: Option<Extension<RequestId>>,
) -> Response {
    serve_document(&origin, request_id, None)
}

// A callback id not in the service's form, or a segment that does not decode, is a path the
// control plane does not serve.
async fn serve_server_document(
    State(origin): State<DocumentOrigin>,
    callback_id: Result<Path<String>, PathRejection>,
    request_id: Option<Extension<RequestId>>,
) -> Response {
    match callback_id {
        Ok(Path(callback_id)) if is_callback_id(&callback_id) => {
            serve_document(&origin, request_id, Some(&callback_id))
        }
        Ok(_) | Err(_) => refuse_method_not_found().await.into_response(),
    }
}

// The document for the callback `callback_id` names, the shared one with none; its `client_id` is
// its own address on this host.
fn serve_document(
    origin: &DocumentOrigin,
    request_id: Option<Extension<RequestId>>,
    callback_id: Option<&str>,
) -> Response {
    let origin = match origin {
        Ok(origin) => origin,
        Err(error) => {
            let request_id = request_id.map(|Extension(request_id)| request_id);
            return ControlPlaneRefusal::refuse_internal_failure(request_id.as_ref(), &**error)
                .into_response();
        }
    };
    let callback = match callback_id {
        None => format!("{LOOPBACK_CALLBACK_ORIGIN}{SHARED_CALLBACK_PATH}"),
        Some(callback_id) => {
            format!("{LOOPBACK_CALLBACK_ORIGIN}{SHARED_CALLBACK_PATH}/{callback_id}")
        }
    };
    let document = json!({
        "client_id": format!("{origin}{}", client_document_path(callback_id)),
        "client_name": CLIENT_NAME,
        "redirect_uris": [callback],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
        "application_type": "native",
    });
    let mut response = Json(document).into_response();
    response.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static(DOCUMENT_CACHE_CONTROL),
    );
    response
}
