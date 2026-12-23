//! Host and state have already matched. Require the expected issuer even on an error.

use std::sync::{Arc, OnceLock, Weak};

use futures::future::BoxFuture;
use sidekicks_contracts::account::sign_in::{AccountSignInAttemptId, AccountSignInFailureReason};
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_mcp::oauth::redirect_receiver::{
    AuthorizationResponse, CallbackAnswer, RedirectCallback, RedirectCallbackOwner,
    RedirectReceiver,
};

use super::HostedSignIn;
use super::oauth_client::RelayOAuthClient;

pub(super) struct CallbackOwner {
    pub(super) service: Weak<HostedSignIn>,
    pub(super) attempt_id: AccountSignInAttemptId,
    pub(super) client: Arc<RelayOAuthClient>,
    pub(super) origin: SiteOrigin,
    pub(super) settled: OnceLock<RedirectReceiver>,
}

impl RedirectCallbackOwner for CallbackOwner {
    fn answer(&self, callback: RedirectCallback) -> BoxFuture<'_, CallbackAnswer> {
        Box::pin(async move {
            if callback.issuer.as_deref() != Some(self.origin.as_str()) {
                return CallbackAnswer::Reject;
            }
            let Some(service) = self.service.upgrade() else {
                return CallbackAnswer::Reject;
            };
            let response = match callback.response {
                AuthorizationResponse::Code(code) => Ok(code),
                AuthorizationResponse::Error { description, .. } => {
                    Err(match description.as_deref() {
                        Some("declined") => AccountSignInFailureReason::Declined,
                        Some("machineKeyChanged") => AccountSignInFailureReason::MachineKeyChanged,
                        _ => AccountSignInFailureReason::Refused,
                    })
                }
            };
            let Some((receiver, outcome)) = service.returned(self.attempt_id, response).await
            else {
                return CallbackAnswer::Reject;
            };
            self.settled.get_or_init(|| receiver);
            match outcome {
                Ok(()) => CallbackAnswer::Redirect(self.client.endpoint("/signed-in")),
                Err(reason) => {
                    let mut target = self.client.endpoint("/sign-in-failed");
                    let value = serde_json::to_value(reason).expect("a failure is one word");
                    target
                        .query_pairs_mut()
                        .append_pair("reason", value.as_str().expect("a failure is text"));
                    CallbackAnswer::Redirect(target)
                }
            }
        })
    }
}
