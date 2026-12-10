//! The client metadata documents a tool server reads as the service's `client_id`.

use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{Request, StatusCode};
use rstest::rstest;
use serde_json::json;

use crate::helpers::{ORIGIN, call, start_relay};

#[rstest]
#[case::shared("/oauth/mcp/client.json", "http://127.0.0.1/callback")]
#[case::per_server(
    "/oauth/mcp/0123456789abcdef/client.json",
    "http://127.0.0.1/callback/0123456789abcdef"
)]
#[tokio::test]
async fn a_document_names_its_own_address_and_one_portless_callback(
    #[case] path: &str,
    #[case] callback: &str,
) {
    let relay = start_relay();
    let request = Request::get(path)
        .body(Body::empty())
        .expect("the request builds");
    let (status, headers, document) = call(&relay.router, request).await;
    assert_eq!(status, StatusCode::OK, "{document}");
    assert_eq!(
        (
            headers
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            headers
                .get(CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
        ),
        (Some("application/json"), Some("public, max-age=300"))
    );
    assert_eq!(
        document,
        json!({
            "client_id": format!("{ORIGIN}{path}"),
            "client_name": "Sidekicks",
            "redirect_uris": [callback],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
            "application_type": "native",
        })
    );
}
