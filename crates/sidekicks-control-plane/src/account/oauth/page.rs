//! The relay's sign-in and result pages. Only the request and code pages read account data.
//! Form values are escaped as text and no script, style or credential comes from another site.

use axum::Router;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Extension, Query, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use html_escape::{encode_double_quoted_attribute, encode_text};
use p256::elliptic_curve::subtle::ConstantTimeEq as _;
use serde::Deserialize;
use sidekicks_contracts::account::oauth::{OAuth32ByteValue, OAuthClientId, OAuthRequestUri};
use sidekicks_contracts::account::sign_in::{
    ACCOUNT_PASSKEY_NOT_VERIFIED, ACCOUNT_RELAY_UNREACHABLE, ACCOUNT_SIGN_IN_REFUSED,
    ACCOUNT_SIGN_IN_UNFINISHED, AccountSignInFailureReason, AccountSignInSource,
};
use sidekicks_contracts::app_identity::APP_DISPLAY_NAME;
use sidekicks_contracts::webauthn::ceremony::{
    WebAuthnAuthenticationOptionsIssue, WebAuthnRegistrationOptionsIssue,
};

use crate::account::oauth::SIGNED_IN_CODE_PATH;
use crate::account::oauth::pending::{Action, PendingRequest};
use crate::account::oauth::refusal::add_no_store;
use crate::account::{AccountRoutes, route_path};
use crate::account_store::{AccountStore, SharedAccountStore, SqlValue};
use crate::server::router::{ControlPlaneRefusal, RequestId};

const SCRIPT: &str = "/oauth/sign-in.js";
const STYLE: &str = "/oauth/sign-in.css";
const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
    connect-src 'self'; img-src 'self'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'";

/// The only two query parameters a pushed authorization request needs.
#[derive(Deserialize)]
pub(crate) struct AuthorizationQuery {
    #[serde(rename = "client_id")]
    _client_id: OAuthClientId,
    request_uri: OAuthRequestUri,
}

/// The approval result, also used for a direct return when no listener could open.
#[derive(Deserialize)]
pub(crate) struct CodeQuery {
    state: OAuth32ByteValue,
    iss: String,
    code: Option<OAuth32ByteValue>,
    error: Option<String>,
    error_description: Option<AccountSignInFailureReason>,
}

#[derive(Deserialize)]
struct CodeRecord {
    machine_name: String,
    started_from: AccountSignInSource,
    state: String,
    code_expires_at: i64,
    issued_family_id: Option<String>,
    family_live: i64,
    redirect_uri: String,
}

#[derive(Deserialize)]
struct FailureQuery {
    reason: AccountSignInFailureReason,
}

/// The sign-in page shows the source of the service's request, never the browser's address.
pub(crate) async fn show_request<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    query: Result<Query<AuthorizationQuery>, QueryRejection>,
) -> Result<Response, ControlPlaneRefusal> {
    let Ok(Query(query)) = query else {
        return Ok(expired());
    };
    let request_id = request_id.map(|Extension(id)| id);
    let settings = routes.read_settings(request_id.as_ref())?;
    let internal = |error: &(dyn std::error::Error + 'static)| {
        ControlPlaneRefusal::refuse_internal_failure(request_id.as_ref(), error)
    };
    let now = (routes.clock)().map_err(|error| internal(&error))?;
    let row = routes
        .store
        .run_step(move |store| PendingRequest::read(store, &query.request_uri, now))
        .await
        .map_err(|error| internal(&error))?;
    let Some(row) = row else { return Ok(expired()) };
    let computer = encode_text(row.machine_name.as_str());
    let sign_in = "Sign in with a passkey";
    let action = row.action();
    let title = match action {
        Action::Create => "Create an account".to_owned(),
        Action::SignIn => sign_in.to_owned(),
        Action::Add => format!("Add <bdi>{computer}</bdi> to this account"),
        Action::Replace => "Replace this computer's key".to_owned(),
    };
    let warning = if action == Action::Replace {
        "<p>The old key stops working</p>"
    } else {
        ""
    };
    let (name, approve) = if action == Action::Create {
        (
            r#"<label>Name<input id="name" autocomplete="name" required></label>"#,
            "Create",
        )
    } else {
        ("", sign_in)
    };
    let decline = row.redirect(settings.origin_text.as_str(), None);
    let content = format!(
        include_str!("../../../js/sign-in/request.html"),
        title = title,
        warning = warning,
        name = name,
        action = action.as_ref(),
        approve = approve,
        computer = computer,
        platform = encode_text(row.platform.as_str()),
        source = encode_text(&row.source_address),
        created = row.created_at,
        decline = encode_double_quoted_attribute(decline.as_str()),
        register = route_path::<WebAuthnRegistrationOptionsIssue>(),
        authenticate = route_path::<WebAuthnAuthenticationOptionsIssue>(),
        code_page = SIGNED_IN_CODE_PATH,
        unreachable = encode_double_quoted_attribute(ACCOUNT_RELAY_UNREACHABLE),
        refused = encode_double_quoted_attribute(ACCOUNT_SIGN_IN_REFUSED),
        passkey_failure = encode_double_quoted_attribute(ACCOUNT_PASSKEY_NOT_VERIFIED),
    );
    Ok(render(&content))
}

/// Shows the code until the server's original deadline. Only a live sign-in shows success.
pub(crate) async fn show_code<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    query: Result<Query<CodeQuery>, QueryRejection>,
) -> Result<Response, ControlPlaneRefusal> {
    let Ok(Query(query)) = query else {
        return Ok(expired());
    };
    let request_id = request_id.map(|Extension(id)| id);
    let settings = routes.read_settings(request_id.as_ref())?;
    if query.iss != settings.origin_text.as_str() {
        return Ok(expired());
    }
    if query.error.as_deref() == Some("access_denied") {
        return Ok(failed(query.error_description));
    }
    let Some(code) = query.code else {
        return Ok(expired());
    };
    let parameter = SqlValue::Text(code.as_str().to_owned());
    let row = routes
        .store
        .run_step(move |store| {
            store.query::<CodeRecord>(
                "SELECT machine_name, started_from, state, code_expires_at, issued_family_id, \
                 EXISTS (SELECT 1 FROM refresh_token_families WHERE family_id = issued_family_id) \
                 AS family_live, redirect_uri FROM authorization_requests WHERE authorization_code = ?1",
                &[parameter],
            )
        })
        .await
        .map_err(|error| {
            ControlPlaneRefusal::refuse_internal_failure(request_id.as_ref(), &error)
        })?;
    let Some(row) = row.first() else {
        return Ok(expired());
    };
    if !bool::from(row.state.as_bytes().ct_eq(query.state.as_str().as_bytes())) {
        return Ok(expired());
    }
    if row.issued_family_id.is_some() {
        // Cancellation or a failed local check can revoke a family after the code was spent.
        return Ok(if row.family_live != 0 {
            signed_in()
        } else {
            expired()
        });
    }
    let now = (routes.clock)().map_err(|error| {
        ControlPlaneRefusal::refuse_internal_failure(request_id.as_ref(), &error)
    })?;
    let seconds = row.code_expires_at - now.as_second();
    if seconds <= 0 {
        return Ok(expired());
    }
    let destination = match row.started_from {
        AccountSignInSource::App => APP_DISPLAY_NAME,
        AccountSignInSource::CommandLine => "the command line",
    };
    let hint = if row.redirect_uri.starts_with("http:") {
        format!(
            "<aside hidden id=\"safari\"><h2>Safari would not return to the app</h2>\
                 <p>Paste the code shown here into {destination} instead</p></aside>"
        )
    } else {
        String::new()
    };
    Ok(render(&format!(
        include_str!("../../../js/sign-in/code.html"),
        destination = destination,
        computer = encode_text(&row.machine_name),
        hint = hint,
        seconds = seconds,
        minutes = seconds / 60,
        remainder = seconds % 60,
        state = row.state,
        code = code.as_str(),
    )))
}

/// Serves the result pages and assets on either host, without waking the account writer.
pub(crate) fn result_pages() -> Router {
    Router::new()
        .route("/signed-in", get(async || signed_in()))
        .route(
            "/sign-in-failed",
            get(async |query: Result<Query<FailureQuery>, QueryRejection>| {
                failed(query.ok().map(|Query(query)| query.reason))
            }),
        )
        .route(
            SCRIPT,
            get(async || {
                asset(
                    "text/javascript; charset=utf-8",
                    include_str!("../../../js/sign-in/passkey.js"),
                )
            }),
        )
        .route(
            STYLE,
            get(async || {
                asset(
                    "text/css; charset=utf-8",
                    include_str!("../../../js/sign-in/style.css"),
                )
            }),
        )
}

fn asset(mime: &'static str, content: &'static str) -> Response {
    protect(([(CONTENT_TYPE, mime)], content).into_response())
}

fn signed_in() -> Response {
    render("<h1>Signed in</h1><p>You can close this tab</p>")
}

fn expired() -> Response {
    let mut page = render(
        "<h1 data-error=\"invalid_request_uri\">This sign-in expired</h1>\
         <p>Start it again from the app or the command line</p>",
    );
    *page.status_mut() = StatusCode::BAD_REQUEST;
    page
}

fn failed(reason: Option<AccountSignInFailureReason>) -> Response {
    if reason == Some(AccountSignInFailureReason::Declined) {
        return render("<h1>Sign-in declined</h1><p>Nothing was changed on this computer</p>");
    }
    let line = reason
        .unwrap_or(AccountSignInFailureReason::Refused)
        .message();
    render(&format!(
        "<h1>{ACCOUNT_SIGN_IN_UNFINISHED}</h1><p>{line} · Go back to {APP_DISPLAY_NAME} to try again</p>",
    ))
}

fn render(content: &str) -> Response {
    protect(
        Html(format!(
            include_str!("../../../js/sign-in/document.html"),
            brand = APP_DISPLAY_NAME,
            script = SCRIPT,
            style = STYLE,
            content = content,
        ))
        .into_response(),
    )
}

fn protect(mut response: Response) -> Response {
    add_no_store(&mut response);
    let headers = response.headers_mut();
    for (name, value) in [
        ("content-security-policy", POLICY),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
        ("cross-origin-opener-policy", "same-origin"),
        ("x-content-type-options", "nosniff"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}
