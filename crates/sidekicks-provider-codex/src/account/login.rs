//! The params of Codex's sign-in request, `account/login/start`, written by hand so a credential
//! it carries stays a secret until the request is encoded.

use std::sync::{Arc, Mutex};

use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;

use crate::account::auth_file::serialize_secret;
use crate::app_server_protocol::ACCOUNT_LOGIN_START_METHOD;
use crate::service::process::LaunchFolders;
use crate::session::errors::{CodexError, CodexUnansweredCause};
use crate::transport::connection::{CodexAppServerConnection, read_codex_object};

/// One `account/login/start` request, its arm named by `type`.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum CodexLoginAccountParams {
    /// A `ChatGPT` sign-in in a browser on this machine, which returns to Codex's own callback.
    Chatgpt {},
    /// A `ChatGPT` sign-in by a device code, finished from a browser on any device.
    ChatgptDeviceCode {},
    /// A `ChatGPT` sign-in's tokens the daemon read from an account's home and hands a service that
    /// keeps no sign-in of its own; Codex holds them in its memory alone.
    #[serde(rename_all = "camelCase")]
    ChatgptAuthTokens {
        /// The sign-in's access token.
        #[serde(serialize_with = "serialize_secret")]
        access_token: SecretString,
        /// The `ChatGPT` workspace the token signs in to.
        chatgpt_account_id: String,
        /// The plan the sign-in's identity token names; `None` lets Codex read it from the access
        /// token's claims.
        chatgpt_plan_type: Option<String>,
    },
    /// A pasted API key the daemon read from where it seals its secrets and hands the service of
    /// the key's account; Codex holds it in its memory alone.
    #[serde(rename_all = "camelCase")]
    ApiKey {
        /// The key.
        #[serde(serialize_with = "serialize_secret")]
        api_key: SecretString,
    },
}

// A browser or device challenge never confirms a handed credential.
#[derive(Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "camelCase")]
enum CredentialReceipt {
    ApiKey {},
    ChatgptAuthTokens {},
}

// Cancellation may withdraw a hand just after the reader takes its answer.
// Finish or revoke the ordered callback before releasing the login lock.
struct PendingHand(Arc<Mutex<bool>>);

impl Drop for PendingHand {
    fn drop(&mut self) {
        *lock(&self.0) = false;
    }
}

impl CodexLoginAccountParams {
    /// Hand credentials to Codex, checking the original folders at dispatch.
    /// Only a matching acknowledgment commits the move in the reader's order.
    pub(crate) async fn hand(
        &self,
        connection: &CodexAppServerConnection,
        folders: &LaunchFolders,
        on_accepted: Option<Box<dyn FnOnce() -> bool + Send>>,
    ) -> Result<(), CodexError> {
        let expected = match self {
            Self::ApiKey { .. } => CredentialReceipt::ApiKey {},
            Self::ChatgptAuthTokens { .. } => CredentialReceipt::ChatgptAuthTokens {},
            Self::Chatgpt {} | Self::ChatgptDeviceCode {} => {
                return Err(CodexError::Transport {
                    detail: "An interactive sign-in cannot hand Codex a credential.".to_owned(),
                    cause: None,
                });
            }
        };
        let (confirmed, confirmation) = oneshot::channel();
        let waiting = PendingHand(Arc::new(Mutex::new(true)));
        let active = Arc::clone(&waiting.0);
        let disconnected = connection.disconnected();
        connection
            .request_login(
                self,
                folders,
                Box::new(move |reply| {
                    let receipt =
                        reply.and_then(|reply| read_codex_object::<CredentialReceipt>(reply.get()));
                    let accepted = {
                        let current = lock(&active);
                        *current
                            && receipt == Some(expected)
                            && !disconnected.is_cancelled()
                            && on_accepted.is_none_or(|apply| apply())
                    };
                    if accepted {
                        let _gone = confirmed.send(());
                    }
                }),
            )
            .await?;
        confirmation
            .await
            .map_err(|_missing| CodexError::Unanswered {
                method: ACCOUNT_LOGIN_START_METHOD.to_owned(),
                cause: CodexUnansweredCause::InvalidReply,
            })
    }
}
