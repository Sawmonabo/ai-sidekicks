//! Machine registration and Remote Control permission on the control plane. The statement chain
//! establishes trust, so rename and removal each carry a statement signed by a trusted key.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::canonical_json::{CanonicalBytes, CanonicalizationRefusal, canonicalize_json};
use crate::device::AppVersion;
use crate::machine::id::MachineId;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::trust_statement::{
    MachineIdentityKey, MachineRemovedStatement, MachineRenamedStatement, PlatformDescription,
    TrustStatementHash,
};
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::base64::Base64Array;
use crate::wire::text::pattern_text;
use crate::wire::{NullableSchema, nullable};

/// The service registers only while signed in and permitted to connect. Sign-in supplies the
/// initial name and only a signed rename can change it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct MachineRegisterRequest {
    /// The machine.
    pub machine_id: MachineId,
    /// The machine's identity key.
    pub identity_key: MachineIdentityKey,
    /// The machine's platform, such as `macOS 15.6`.
    pub platform: PlatformDescription,
    /// The service's version.
    pub service_version: AppVersion,
}

/// Read the account's permission before resuming Remote Control on this machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct MachineRemoteControlReadRequest {
    /// The machine to check.
    pub machine_id: MachineId,
}

/// Only the selected machine can opt in. Any signed-in device on the account can opt it out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct MachineRemoteControlUpdateRequest {
    /// The machine to change.
    pub machine_id: MachineId,
    /// Whether to allow Remote Control.
    pub enabled: bool,
    /// The head used to choose another computer to disable. Null for this computer.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<TrustStatementHash>")]
    pub expected_head: Option<TrustStatementHash>,
}

/// The permission held by the account, including when the machine is offline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct MachineRemoteControlResponse {
    /// Whether the account allows the machine to connect.
    pub enabled: bool,
}

/// The latest statement the signed-in machine has verified and applied locally.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct MachineStatementAcknowledgeRequest {
    /// The account chain head that the machine has applied.
    pub statement_head: TrustStatementHash,
}

/// A rename, as the `machine.renamed` statement a trusted key signs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct MachineRenameRequest {
    /// The signed statement.
    #[garde(dive)]
    pub statement: MachineRenamedStatement,
}

/// A removal, as the `machine.removed` statement a trusted key signs. The machine comes back
/// only by being linked again, under a new identity key and its same id.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct MachineRemoveRequest {
    /// The signed statement.
    #[garde(dive)]
    pub statement: MachineRemovedStatement,
}

pattern_text! {
    /// A challenge record's value: the 43 base64url characters of a SHA-256 digest.
    pub struct CertificateChallengeValue("^[A-Za-z0-9_-]{43}$");
}

/// A machine's short-lived DNS-01 proof. Only the relay derives its record name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct MachineCertificateChallengeUpdateRequest {
    /// The machine on whose behalf the daemon calls.
    pub machine_id: MachineId,
    /// The TXT value supplied by the ACME client.
    pub challenge_value: CertificateChallengeValue,
    /// The enrolled identity key's Ed25519 signature over [`challenge_bytes`].
    pub machine_signature: Base64Array<64>,
}

/// The exact unsigned members covered by the machine and verified by the relay.
pub fn challenge_bytes(
    machine_id: &MachineId,
    challenge_value: &CertificateChallengeValue,
) -> Result<CanonicalBytes, CanonicalizationRefusal> {
    canonicalize_json(&serde_json::json!({
        "machineId": machine_id,
        "challengeValue": challenge_value,
    }))
}

methods! {
    /// The machine procedures the control plane serves.
    pub const MACHINE_METHOD_DESCRIPTORS = [
        /// Reads the account's switch before registration.
        MachineRemoteControlRead = query "machine.remoteControl.read" {
            mutating: false,
            params: MachineRemoteControlReadRequest,
            result: MachineRemoteControlResponse,
            refusals: [MachinePermissionDenied],
        },
        /// Records an explicit change to Remote Control permission.
        MachineRemoteControlUpdate = mutation "machine.remoteControl.update" {
            mutating: true,
            params: MachineRemoteControlUpdateRequest,
            result: MachineRemoteControlResponse,
            refusals: [MachinePermissionDenied, MachineRemoteControlOnlyAtThisComputer, DeviceStatementRefused],
        },
        /// Confirms the machine's key and permission and refreshes platform and version.
        MachineRegister = mutation "machine.register" {
            mutating: true,
            params: MachineRegisterRequest,
            result: EmptyPayload,
            refusals: [MachineKeyChanged, MachinePermissionDenied, MachineRemoteControlOff],
        },
        /// Records how far this machine has applied pending revocations.
        MachineStatementAcknowledge = mutation "machine.statement.acknowledge" {
            mutating: true,
            params: MachineStatementAcknowledgeRequest,
            result: EmptyPayload,
            refusals: [MachinePermissionDenied, DeviceStatementNotFound],
        },
        /// Renames the machine.
        MachineRename = mutation "machine.rename" {
            mutating: true,
            params: MachineRenameRequest,
            result: EmptyPayload,
            refusals: [MachinePermissionDenied, DeviceStatementRefused],
        },
        /// Removes the machine.
        MachineRemove = mutation "machine.remove" {
            mutating: true,
            params: MachineRemoveRequest,
            result: EmptyPayload,
            refusals: [MachinePermissionDenied, DeviceStatementRefused],
        },
        /// Writes the DNS challenge record for the machine's wildcard certificate.
        MachineCertificateChallengeUpdate = mutation "machine.certificateChallenge.update" {
            mutating: true,
            params: MachineCertificateChallengeUpdateRequest,
            result: EmptyPayload,
            refusals: [MachinePermissionDenied],
        },
    ];
}

/// The module's TypeScript face. The daemon sends these requests and the control plane and the
/// relay read them, all in Rust, so no method table is written and no definition is checked.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "machine/registration",
    doc: "A machine's registration, Remote Control permission, name and certificate requests.",
    definitions: &[
        Definition::read::<MachineRegisterRequest>(),
        Definition::read::<MachineRemoteControlReadRequest>(),
        Definition::read::<MachineRemoteControlUpdateRequest>(),
        Definition::read::<MachineRemoteControlResponse>().checked(),
        Definition::read::<MachineStatementAcknowledgeRequest>(),
        Definition::read::<MachineRenameRequest>(),
        Definition::read::<MachineRemoveRequest>(),
        Definition::read::<CertificateChallengeValue>(),
        Definition::read::<MachineCertificateChallengeUpdateRequest>(),
    ],
    constants: &[],
    method_tables: &[&MACHINE_METHOD_DESCRIPTORS],
};

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::MachineCertificateChallengeUpdateRequest;
    use crate::machine::zone::MachineZone;
    use crate::wire::base64::Base64Array;

    const DIGEST: &str = "n4bQgYhMfWWaL-qgxVrQFaO_TxsrC4Is0V1sFbDwCgg";
    const NAME: &str = "machine.example.com";

    /// Three full labels and one of 12 just fit alongside the machine and challenge labels.
    fn name_of_last_label(last_label_len: usize) -> String {
        let labels = ["a".repeat(63), "b".repeat(63), "c".repeat(63)].join(".");
        format!("{labels}.{}", "d".repeat(last_label_len))
    }

    #[rstest]
    #[case::challenge_record(NAME.to_owned(), DIGEST.to_owned(), true)]
    #[case::past_the_dns_bound(name_of_last_label(13), DIGEST.to_owned(), false)]
    #[case::other_record("_dmarc.example.com".to_owned(), DIGEST.to_owned(), false)]
    #[case::trailing_line(format!("{NAME}\n"), DIGEST.to_owned(), false)]
    #[case::label_over_63(NAME.replace("machine", &"a".repeat(64)), DIGEST.to_owned(), false)]
    #[case::short_value(NAME.to_owned(), DIGEST[1..].to_owned(), false)]
    #[case::padded_value(NAME.to_owned(), format!("{}=", &DIGEST[1..]), false)]
    fn a_challenge_request_writes_only_a_challenge_record(
        #[case] name: String,
        #[case] value: String,
        #[case] is_accepted: bool,
    ) {
        let request = serde_json::json!({
            "machineId": "machine",
            "challengeValue": value,
            "machineSignature": Base64Array::new([0; 64])
        });
        let parsed = serde_json::from_value::<MachineCertificateChallengeUpdateRequest>(request);
        assert_eq!(
            parsed.is_ok_and(|request| MachineZone::new(&request.machine_id, &name).is_some()),
            is_accepted
        );
    }
}
