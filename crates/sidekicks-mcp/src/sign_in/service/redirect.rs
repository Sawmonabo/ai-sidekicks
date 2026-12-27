//! Bind once the client is known. A provider can briefly own the same port while
//! reporting its redirect, so wait for the full read before opening our listener.

use std::error::Error;

use sidekicks_provider::driver::contract::sign_in::{McpSignInCallback, RedirectAddress};

use crate::oauth::redirect_receiver::{CallbackPath, RedirectListener, RedirectReceiverError};
use crate::sign_in::address_digest::ServerAddressDigest;
use crate::sign_in::registration::ClientRequest;
use crate::sign_in::service::OwnerIssuedClient;

/// The redirect selected by the server owner, or the daemon's own address.
pub(super) struct SignInRedirect<'a> {
    owner: Option<&'a OwnerIssuedClient>,
    digest: &'a ServerAddressDigest,
    is_issuer_in_response: bool,
}

impl<'a> SignInRedirect<'a> {
    /// Keep the issuer decision for the daemon's own path only.
    pub(super) fn choose(
        owner: Option<&'a OwnerIssuedClient>,
        is_issuer_in_response: bool,
        digest: &'a ServerAddressDigest,
    ) -> Self {
        Self {
            owner,
            digest,
            is_issuer_in_response,
        }
    }

    /// A previously admitted provider or native account needs no extra login or listener.
    pub(super) fn request<'request>(
        &'request self,
        scopes: &'request [String],
        listener: &'request mut Option<RedirectListener>,
    ) -> ClientRequest<'request> {
        ClientRequest {
            server_digest: self.digest,
            redirect_address: Box::pin(self.bind(listener)),
            owner_client_id: self.owner.and_then(|owner| owner.client_id.as_deref()),
            owner_client_secret: self.owner.and_then(|owner| owner.client_secret.as_ref()),
            scopes,
        }
    }

    async fn bind(
        &self,
        listener: &mut Option<RedirectListener>,
    ) -> Result<Option<RedirectAddress>, Box<dyn Error + Send + Sync>> {
        let selected = self.owner.and_then(|owner| owner.callback.as_ref());
        let callback = match selected {
            Some(McpSignInCallback::Reported { read, .. }) => Some(read().await?),
            Some(McpSignInCallback::Declared(address)) => Some(address.clone()),
            None => None,
        };
        let path = if callback.is_some() || self.is_issuer_in_response {
            CallbackPath::Shared
        } else {
            CallbackPath::PerServer(self.digest.as_str())
        };
        match RedirectListener::bind(callback.as_ref(), path).await {
            // A declared IP callback can request a free port. A reported redirect
            // already includes the provider's port and must be served verbatim.
            Ok(bound)
                if matches!(selected, Some(McpSignInCallback::Reported { .. }))
                    && callback.as_ref() != Some(bound.redirect_address()) =>
            {
                Ok(None)
            }
            Ok(bound) => {
                let address = bound.redirect_address().clone();
                *listener = Some(bound);
                Ok(Some(address))
            }
            Err(error @ RedirectReceiverError::Bind(_)) => Err(Box::new(error)),
            Err(
                RedirectReceiverError::NotHttp { .. }
                | RedirectReceiverError::NotLoopback { .. }
                | RedirectReceiverError::UnusablePath { .. }
                | RedirectReceiverError::UnreadablePort { .. },
            ) => Ok(None),
        }
    }
}
