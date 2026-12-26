//! Each call gets a new proof, bound to the exact target and access token it sends.

use std::error::Error;
use std::sync::Arc;

use futures::future::BoxFuture;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use reqwest::{Method, StatusCode};
use serde::Serialize;
use sidekicks_contracts::account::sign_in::AccountDelete;
use sidekicks_contracts::dpop::DPOP_AUTHORIZATION_SCHEME;
use sidekicks_contracts::method::Method as ContractMethod;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::webauthn::ceremony::AccessToken;
use sidekicks_mcp::oauth::dpop_proof::{DpopKey, DpopSendError, make_proof, read_response};

use super::oauth_client::{CALL_TIMEOUT, RelayOAuthClient, RelayOAuthError, read_reply};
use crate::control_plane_credential::{
    DPOP_PROOF_HEADER_NAME, DaemonCredentialAttempt, DaemonCredentialMaterial,
    DaemonCredentialProvider, check_dpop_credential_material,
};

/// One issuer and the proof provider for its current access token.
pub(super) struct SignedCalls {
    pub(super) client: Arc<RelayOAuthClient>,
    credentials: Arc<dyn DaemonCredentialProvider>,
}

struct AccessCredentials {
    client: Arc<RelayOAuthClient>,
    key: Arc<DpopKey>,
    token: AccessToken,
}

impl SignedCalls {
    /// The same provider signs the first calls before persistence and the calls after a trade.
    pub(super) fn new(
        client: &Arc<RelayOAuthClient>,
        key: &Arc<DpopKey>,
        token: AccessToken,
    ) -> Self {
        Self {
            client: Arc::clone(client),
            credentials: Arc::new(AccessCredentials {
                client: Arc::clone(client),
                key: Arc::clone(key),
                token,
            }),
        }
    }

    /// Sends one authenticated request, with no redirect or fallback to another credential.
    pub(super) async fn call<M: ContractMethod>(
        &self,
        params: &M::Params,
    ) -> Result<M::Result, RelayOAuthError> {
        self.send::<M>(params).await
    }

    /// The relay identifies the account by the signed grant. Local confirmation stays here.
    pub(super) async fn delete_account(&self) -> Result<EmptyPayload, RelayOAuthError> {
        self.send::<AccountDelete>(&EmptyPayload {}).await
    }

    async fn send<M: ContractMethod>(
        &self,
        params: &impl Serialize,
    ) -> Result<M::Result, RelayOAuthError> {
        let endpoint = self.client.endpoint(M::DESCRIPTOR.method);
        let attempt = DaemonCredentialAttempt {
            htm: Method::POST,
            htu: endpoint.clone(),
        };
        let material = self
            .credentials
            .mint_for_attempt(attempt)
            .await
            .map_err(RelayOAuthError::Credential)?;
        check_dpop_credential_material(&material)
            .map_err(|error| RelayOAuthError::Credential(Box::new(error)))?;
        let response = self
            .client
            .http()?
            .post(endpoint)
            .headers(material.headers().clone())
            .json(params)
            .timeout(CALL_TIMEOUT)
            .send()
            .await
            .map_err(DpopSendError::from)?;
        let reply = read_response(response).await?;
        self.client.learn_relay_clock(&reply.headers);
        read_reply(&reply, StatusCode::OK)
    }
}

impl DaemonCredentialProvider for AccessCredentials {
    fn mint_for_attempt(
        &self,
        attempt: DaemonCredentialAttempt,
    ) -> BoxFuture<'_, Result<DaemonCredentialMaterial, Box<dyn Error + Send + Sync>>> {
        Box::pin(async move {
            let token = self.token.as_str();
            let proof = make_proof(
                &self.key,
                &attempt.htm,
                &attempt.htu,
                Some(token),
                None,
                self.client.issued_at(),
            )?;
            let mut headers = HeaderMap::new();
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("{DPOP_AUTHORIZATION_SCHEME} {token}"))?,
            );
            headers.insert(DPOP_PROOF_HEADER_NAME, HeaderValue::from_str(&proof)?);
            Ok(DaemonCredentialMaterial::new(headers))
        })
    }
}
