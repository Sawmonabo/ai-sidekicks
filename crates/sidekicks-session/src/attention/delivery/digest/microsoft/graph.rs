//! One Graph send. The message has one recipient, no attachments and no copy in Sent Items.

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use futures::stream;
use oauth2::AccessToken;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, WWW_AUTHENTICATE};
use reqwest::{Body, Response, StatusCode};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::attention::AttentionDeliveryRefusalStage;
use sidekicks_std::outbound_http::{
    BEARER_AUTHORIZATION_SCHEME, read_auth_param, read_capped_body,
};

use super::{DigestError, EmailDigest, MailMessage, MailResult, REQUEST_TIMEOUT, Stamp};

// Hand off one TLS record at a time so a large digest isn't marked sent at its first byte.
const CHUNK_BYTES: usize = 16 * 1024;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SendMail<'a> {
    message: Message<'a>,
    save_to_sent_items: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Message<'a> {
    subject: &'a str,
    body: TextBody<'a>,
    to_recipients: [Recipient<'a>; 1],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TextBody<'a> {
    content_type: &'static str,
    content: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Recipient<'a> {
    email_address: EmailAddress<'a>,
}

#[derive(Serialize)]
struct EmailAddress<'a> {
    address: &'a str,
}

#[derive(Deserialize)]
struct GraphError {
    error: ErrorCode,
}

#[derive(Deserialize)]
struct ErrorCode {
    code: String,
}

impl EmailDigest {
    /// Stamps before the first body byte. A positive refusal clears it, but an ambiguous
    /// disconnect after the final chunk leaves it set to prevent duplicate mail.
    pub(super) async fn post_message(
        &self,
        send_to: &str,
        recipient: String,
        message: &MailMessage,
        access: AccessToken,
        stamp: &mut Stamp,
    ) -> Result<MailResult, DigestError> {
        let client = match self.microsoft.http.client() {
            Ok(client) => client,
            Err(error) => return Ok(network_failure(error, stamp)),
        };
        let bytes = encode_message(send_to, message);
        let post = client
            .post(&*self.microsoft.send_endpoint)
            .bearer_auth(access.secret())
            .timeout(REQUEST_TIMEOUT)
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, bytes.len())
            .body(stream_body(bytes, stamp.retention()));
        stamp.commit().await?;
        let response = match post.send().await {
            Ok(response) => response,
            Err(error) => return Ok(network_failure(error, stamp)),
        };
        let status = response.status();
        tracing::debug!(
            status = status.as_u16(),
            "Microsoft Graph answered the mail request"
        );
        if status == StatusCode::ACCEPTED {
            stamp.retain();
            return Ok(MailResult::Delivered);
        }
        if status.is_server_error() && status != StatusCode::SERVICE_UNAVAILABLE {
            stamp.retain();
            return Ok(MailResult::Unreachable);
        }
        stamp.release();
        Ok(match status {
            StatusCode::UNAUTHORIZED => {
                self.mark_refused(recipient).await;
                MailResult::SignInRefused(None)
            }
            StatusCode::FORBIDDEN => {
                if requires_claims(response).await {
                    tracing::info!("the organization's access policy refused the mail request");
                }
                MailResult::SignInRefused(None)
            }
            StatusCode::NOT_FOUND => {
                MailResult::Refused(AttentionDeliveryRefusalStage::Address, None)
            }
            StatusCode::TOO_MANY_REQUESTS => MailResult::Unreachable,
            _ if status.is_client_error() => {
                MailResult::Refused(AttentionDeliveryRefusalStage::Message, None)
            }
            _ => MailResult::Unreachable,
        })
    }
}

fn encode_message(send_to: &str, message: &MailMessage) -> Bytes {
    let envelope = SendMail {
        message: Message {
            subject: &message.subject,
            body: TextBody {
                content_type: "Text",
                content: &message.body,
            },
            to_recipients: [Recipient {
                email_address: EmailAddress { address: send_to },
            }],
        },
        save_to_sent_items: false,
    };
    Bytes::from(serde_json::to_vec(&envelope).expect("the mail request holds text and a flag"))
}

fn stream_body(mut bytes: Bytes, retain: Arc<AtomicBool>) -> Body {
    Body::wrap_stream(stream::iter(std::iter::from_fn(move || {
        if bytes.is_empty() {
            return None;
        }
        let chunk = bytes.split_to(bytes.len().min(CHUNK_BYTES));
        if bytes.is_empty() {
            retain.store(true, Ordering::Release);
        }
        Some(Ok::<_, Infallible>(chunk))
    })))
}

fn network_failure(error: reqwest::Error, stamp: &mut Stamp) -> MailResult {
    let error = error.without_url();
    if error.is_connect() {
        stamp.release();
        MailResult::Unreachable
    } else if error.is_timeout() {
        MailResult::TimedOut
    } else {
        MailResult::Unreachable
    }
}

// Conditional Access can name the challenge in either place. Neither the text nor any of the
// claims are logged, and a policy refusal does not revoke the account.
async fn requires_claims(response: Response) -> bool {
    const CLAIMS: &str = "insufficient_claims";
    if response
        .headers()
        .get_all(WWW_AUTHENTICATE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|challenge| {
            read_auth_param(challenge, BEARER_AUTHORIZATION_SCHEME, "error").as_deref()
                == Some(CLAIMS)
        })
    {
        return true;
    }
    match read_capped_body(response, 64 * 1024).await {
        Ok(body) => serde_json::from_slice::<GraphError>(&body)
            .is_ok_and(|answer| answer.error.code.eq_ignore_ascii_case(CLAIMS)),
        Err(_unreadable) => {
            tracing::debug!("the Graph refusal had no readable body");
            false
        }
    }
}
