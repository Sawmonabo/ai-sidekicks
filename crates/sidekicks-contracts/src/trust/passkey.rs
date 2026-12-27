//! The passkey check's one shape: the options a sign-in's assertion is checked with, as
//! `SimpleWebAuthn`'s `verifyAuthenticationResponse` reads them, and the verdict it answers. Both
//! cross as JSON, so the control plane's Worker and the daemon's engine hand the same library the
//! same text. A verdict is read only once it says `verified: true`; every other answer, whatever
//! else it carries, is a refusal.

use std::borrow::Cow;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::trust::canonical::passkey_challenge;
use crate::trust_statement::{PasskeyPublicKey, TrustStatementHash, TrustStatementSignature};
use crate::webauthn::ceremony::{
    AssertionResponse, AuthenticationResponse, CeremonyPart, PublicKeyCredentialType,
};
use crate::wire::record::JsonRecord;

#[cfg(all(feature = "native-passkey", not(target_arch = "wasm32")))]
pub mod native;

/// `verifyAuthenticationResponse`'s options: the assertion, the challenge, origins and relying
/// party it must name, and the stored passkey it is checked under. User verification is required.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationCheck<'a> {
    /// The assertion.
    pub response: Cow<'a, AuthenticationResponse>,
    /// The challenge the assertion must sign, base64url.
    pub expected_challenge: Cow<'a, str>,
    /// Every origin the assertion may carry, compared exactly.
    pub expected_origin: &'a [String],
    /// The relying party id.
    #[serde(rename = "expectedRPID")]
    pub expected_rp_id: &'a str,
    /// The passkey the assertion is checked under.
    pub credential: CredentialCheck<'a>,
    /// Whether the authenticator must have verified the person.
    pub require_user_verification: bool,
}

/// The passkey an assertion is checked under, as `verifyAuthenticationResponse` names it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialCheck<'a> {
    /// The credential id.
    pub id: &'a str,
    /// The COSE public key as base64url text.
    pub public_key: &'a str,
    /// The signature counter last stored; 0 where none is kept, which checks no counter.
    pub counter: u32,
}

/// The check of a statement's passkey `signature` under `passkey`, the key the chain's
/// `account.passkey.added` gave it: the assertion's three parts as the response, and as challenge
/// the one made from the signature's nonce and `statement_hash`. The chain keeps no counter, so
/// none is checked. `None` for a device's or a machine's signature, which
/// [`crate::trust::signature::verify_statement_signature`] checks.
pub fn build_statement_check<'a>(
    signature: &'a TrustStatementSignature,
    statement_hash: &TrustStatementHash,
    passkey: &'a PasskeyPublicKey,
    relying_party_id: &'a str,
    origins: &'a [String],
) -> Option<AuthenticationCheck<'a>> {
    let TrustStatementSignature::Passkey {
        passkey_id,
        authenticator_data,
        client_data_json,
        signature,
        challenge_nonce,
    } = signature
    else {
        return None;
    };
    let ceremony_part = |part: Vec<u8>| {
        CeremonyPart::encode(&part).expect("a statement's assertion part fits a ceremony part")
    };
    let response = AuthenticationResponse {
        id: passkey_id.clone(),
        raw_id: passkey_id.clone(),
        response: AssertionResponse {
            client_data_json: ceremony_part(client_data_json.decode()),
            authenticator_data: ceremony_part(authenticator_data.decode()),
            signature: ceremony_part(signature.decode()),
            user_handle: None,
            attestation_object: None,
        },
        authenticator_attachment: None,
        client_extension_results: JsonRecord::default(),
        credential_type: PublicKeyCredentialType::Value,
    };
    let challenge = passkey_challenge(&challenge_nonce.decode(), statement_hash);
    Some(AuthenticationCheck {
        response: Cow::Owned(response),
        expected_challenge: Cow::Owned(challenge.as_str().to_owned()),
        expected_origin: origins,
        expected_rp_id: relying_party_id,
        credential: CredentialCheck {
            id: passkey_id.as_str(),
            public_key: passkey.cose_key.as_str(),
            counter: 0,
        },
        require_user_verification: true,
    })
}

/// Reads a verifier's `verdict` as `T`, reading nothing of it before its `verified` is exactly
/// `true`, since the library's result does not narrow on that flag and a refused verdict may still
/// carry figures; `None` for a refusal. Fails when the text is no JSON or a verified verdict does
/// not read as `T`.
pub fn read_verdict<T: DeserializeOwned>(verdict: &str) -> Result<Option<T>, serde_json::Error> {
    let verdict: serde_json::Value = serde_json::from_str(verdict)?;
    if verdict.get("verified") != Some(&serde_json::Value::Bool(true)) {
        return Ok(None);
    }
    Ok(Some(serde_json::from_value(verdict)?))
}
