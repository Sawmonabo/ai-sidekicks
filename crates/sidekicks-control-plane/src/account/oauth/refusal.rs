//! What the OAuth routes read and how they refuse: an urlencoded form held to its contract, and the
//! RFC 6749 §5.2 error reply, always 400 with `Cache-Control: no-store`.

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Form, FromRequest, Request};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::de::DeserializeOwned;
use sidekicks_contracts::account::oauth::{
    OAUTH_CLIENT_ID, OAuthErrorCode, OAuthErrorDescription, OAuthErrorResponse,
};
use url::form_urlencoded;

use crate::account::token::dpop_proof::ProofFault;
use crate::server::router::{ControlPlaneRefusal, RequestId};

/// The value every OAuth reply carries in `Cache-Control` (RFC 6749 §5.1).
const NO_STORE: &str = "no-store";

/// An OAuth route's refusal: the RFC 6749 §5.2 error reply, or a control plane refusal that is
/// not the route's own answer (the logged 500, a body over the limit).
#[derive(Debug)]
pub(crate) enum OAuthRefusal {
    /// The error reply, answered 400: no client authenticates by header, so none is 401.
    Refused(OAuthErrorResponse),
    /// The control plane's own refusal.
    ControlPlane(ControlPlaneRefusal),
}

impl OAuthRefusal {
    /// The error `error` with no description.
    pub(crate) fn refuse(error: OAuthErrorCode) -> Self {
        Self::Refused(OAuthErrorResponse {
            error,
            error_description: None,
        })
    }

    /// The error `error` naming its cause `description`.
    pub(crate) fn refuse_with(error: OAuthErrorCode, description: OAuthErrorDescription) -> Self {
        Self::Refused(OAuthErrorResponse {
            error,
            error_description: Some(description),
        })
    }

    /// Logs `error` with the request's id and answers the logged 500.
    pub(crate) fn refuse_internal_failure(
        request_id: Option<&RequestId>,
        error: &(dyn std::error::Error + 'static),
    ) -> Self {
        Self::ControlPlane(ControlPlaneRefusal::refuse_internal_failure(
            request_id, error,
        ))
    }
}

impl IntoResponse for OAuthRefusal {
    fn into_response(self) -> Response {
        match self {
            Self::Refused(reply) => {
                let mut response = (StatusCode::BAD_REQUEST, Json(reply)).into_response();
                add_no_store(&mut response);
                response
            }
            Self::ControlPlane(refusal) => refusal.into_response(),
        }
    }
}

/// A refused token-request proof: `invalid_dpop_proof`, naming `clockSkewed` when its time fell
/// outside the window.
pub(crate) fn refuse_proof(fault: ProofFault) -> OAuthRefusal {
    match fault {
        ProofFault::OutsideWindow => OAuthRefusal::refuse_with(
            OAuthErrorCode::InvalidDpopProof,
            OAuthErrorDescription::ClockSkewed,
        ),
        ProofFault::NotOneHeader
        | ProofFault::Malformed
        | ProofFault::WrongType
        | ProofFault::CriticalExtension
        | ProofFault::BadKey
        | ProofFault::BadSignature
        | ProofFault::OtherRequest
        | ProofFault::WrongAth
        | ProofFault::BadJti => OAuthRefusal::refuse(OAuthErrorCode::InvalidDpopProof),
    }
}

/// Marks `response` as one no cache keeps, as every token and error reply is.
pub(crate) fn add_no_store(response: &mut Response) {
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
}

/// An OAuth route's urlencoded form read as `T`. A parameter sent empty is dropped first, so it
/// reads as absent; a parameter `T` does not name is ignored (RFC 6749 §3.1); a client id other
/// than the service's is `invalid_client`; a repeated parameter, a missing or malformed one or
/// another content type is `invalid_request`; a body over the limit keeps the router's 413.
#[derive(Clone, Debug)]
pub(crate) struct OAuthForm<T>(pub(crate) T);

impl<T, S> FromRequest<S> for OAuthForm<T>
where
    T: DeserializeOwned + garde::Validate<Context = ()> + Send + 'static,
    S: Send + Sync,
{
    type Rejection = OAuthRefusal;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let pairs = OAuthFormPairs::from_request(request, state).await?;
        Ok(Self(pairs.read().await?))
    }
}

/// An OAuth route's form as its kept pairs, before it is read as one contract: the token route
/// reads `grant_type` first to choose which. Refuses as [`OAuthForm`] does.
#[derive(Clone, Debug)]
pub(crate) struct OAuthFormPairs {
    content_type: Option<HeaderValue>,
    pairs: Vec<(String, String)>,
}

impl OAuthFormPairs {
    /// The value of the first `name` parameter, if one was sent.
    pub(crate) fn find(&self, name: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(sent, _)| sent == name)
            .map(|(_, value)| value.as_str())
    }

    /// Reads the pairs as `T`, held to its contract; refuses as [`OAuthForm`] does.
    pub(crate) async fn read<T>(self) -> Result<T, OAuthRefusal>
    where
        T: DeserializeOwned + garde::Validate<Context = ()> + Send + 'static,
    {
        let mut kept = form_urlencoded::Serializer::new(String::new());
        for (name, value) in &self.pairs {
            kept.append_pair(name, value);
        }
        // The kept pairs are read as the form, with the content type the caller sent.
        let mut request = Request::new(Body::from(kept.finish()));
        *request.method_mut() = Method::POST;
        if let Some(content_type) = self.content_type {
            request.headers_mut().insert(CONTENT_TYPE, content_type);
        }
        let Ok(Form(form)) = Form::<T>::from_request(request, &()).await else {
            return Err(OAuthRefusal::refuse(OAuthErrorCode::InvalidRequest));
        };
        form.validate()
            .map_err(|_report| OAuthRefusal::refuse(OAuthErrorCode::InvalidRequest))?;
        Ok(form)
    }
}

impl<S> FromRequest<S> for OAuthFormPairs
where
    S: Send + Sync,
{
    type Rejection = OAuthRefusal;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let content_type = request.headers().get(CONTENT_TYPE).cloned();
        let body = Bytes::from_request(request, state)
            .await
            .map_err(|rejection| {
                if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    OAuthRefusal::ControlPlane(ControlPlaneRefusal::BodyTooLarge)
                } else {
                    OAuthRefusal::refuse(OAuthErrorCode::InvalidRequest)
                }
            })?;
        let mut pairs = Vec::new();
        for (name, value) in form_urlencoded::parse(&body) {
            if value.is_empty() {
                continue;
            }
            // No client authenticates, so a client id other than the service's is the one refusal
            // RFC 6749 §5.2 names for it.
            if name == "client_id" && value != OAUTH_CLIENT_ID {
                return Err(OAuthRefusal::refuse(OAuthErrorCode::InvalidClient));
            }
            pairs.push((name.into_owned(), value.into_owned()));
        }
        Ok(Self {
            content_type,
            pairs,
        })
    }
}
