//! Native hosts use the same bundled checks as a machine and the same list as the Worker.

use sidekicks_contracts::trust::passkey::native::PasskeyCheck;
use sidekicks_std::outbound_http::{outbound_client_builder, read_capped_body};

use crate::account::webauthn::authenticator_list::{
    AuthenticatorList, AuthenticatorListError, LIST_URL, LIST_WAIT,
};
use crate::account::webauthn::verifier::{PasskeyVerifier, VerifierError};

const ENGINE: &str = include_str!("../../../../sidekicks-daemon/js/dist/passkey.mjs");

#[derive(Clone, Copy)]
pub(super) struct Verifier;

impl PasskeyVerifier for Verifier {
    async fn verify_registration(&self, check: String) -> Result<String, VerifierError> {
        PasskeyCheck::Registration
            .run(ENGINE, check)
            .await
            .map_err(|error| VerifierError::Run(error.to_string()))
    }

    async fn verify_authentication(&self, check: String) -> Result<String, VerifierError> {
        PasskeyCheck::Authentication
            .run(ENGINE, check)
            .await
            .map_err(|error| VerifierError::Run(error.to_string()))
    }
}

#[derive(Clone, Copy)]
pub(super) struct CommunityList;

impl AuthenticatorList for CommunityList {
    async fn fetch_list(&self) -> Result<String, AuthenticatorListError> {
        const MAX_LIST_BYTES: usize = 1024 * 1024;
        let response = outbound_client_builder(0)
            .timeout(LIST_WAIT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(failed)?
            .get(LIST_URL)
            .send()
            .await
            .map_err(failed)?
            .error_for_status()
            .map_err(failed)?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(AuthenticatorListError::Fetch(response.status().to_string()));
        }
        let bytes = read_capped_body(response, MAX_LIST_BYTES)
            .await
            .map_err(failed)?;
        String::from_utf8(bytes).map_err(failed)
    }
}

fn failed(error: impl std::fmt::Display) -> AuthenticatorListError {
    AuthenticatorListError::Fetch(error.to_string())
}
