//! Public passkey changes on the signed-in account. Once the account has a trust
//! chain, changing a credential also requires the corresponding signed statement.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::ceremony::WebAuthnTransactionId;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::trust_statement::{
    AccountPasskeyAddedStatement, AccountPasskeyRemovedStatement, PasskeyId,
};
use crate::typescript::{Definition, TypeScriptModule};

/// Publish the key the registration verifier returned with its signed addition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WebAuthnCredentialActivateRequest {
    /// The original registration transaction.
    pub transaction_id: WebAuthnTransactionId,
    /// The device's addition over the attested key and current chain head.
    #[garde(dive)]
    pub statement: AccountPasskeyAddedStatement,
}

/// The passkey being removed. A missing or foreign key always answers as removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum WebAuthnCredentialRevokeRequest {
    /// The id alone suffices only before the chain opens.
    PasskeyId(PasskeyId),
    /// The removal signed over the current head.
    Statement(#[garde(dive)] AccountPasskeyRemovedStatement),
}

methods! {
    /// The signed-in passkey changes, one POST at each method name.
    pub const WEBAUTHN_CREDENTIAL_METHOD_DESCRIPTORS = [
        /// Activates the verified credential and publishes its signed addition together.
        WebAuthnCredentialActivate = mutation "webauthn.credential.activate" {
            mutating: true,
            params: WebAuthnCredentialActivateRequest,
            result: EmptyPayload,
            refusals: [AuthTokenExpired, AuthTokenInvalid, AuthDpopMismatch,
                AccountPasskeyChallengeInvalid, AccountPasskeyVerificationFailed, DeviceStatementRefused],
        },
        /// Revokes one of the signed-in account's passkeys.
        WebAuthnCredentialRevoke = mutation "webauthn.credential.revoke" {
            mutating: true,
            params: WebAuthnCredentialRevokeRequest,
            result: EmptyPayload,
            refusals: [AuthTokenExpired, AuthTokenInvalid, AuthDpopMismatch, DeviceStatementRefused],
        },
    ];
}

/// The TypeScript module of signed passkey changes.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "webauthn/credential",
    doc: "The signed-in account's passkey activation and removal.",
    definitions: &[
        Definition::read::<WebAuthnCredentialActivateRequest>(),
        Definition::read::<WebAuthnCredentialRevokeRequest>(),
    ],
    constants: &[],
    method_tables: &[&WEBAUTHN_CREDENTIAL_METHOD_DESCRIPTORS],
};
