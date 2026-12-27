//! The single-use link shared by a trusted caller and its new device.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{AppVersion, PairingId};
use crate::account::oauth::OAuth32ByteValue;
use crate::machine::id::MachineId;
use crate::trust_statement::{
    ChannelPublicKey, DeviceLinkedStatement, IdentityPublicKey, MachineAddedStatement,
    MachineIdentityKey, PlatformDescription, TrustName, TrustStatementHash,
};
use crate::webauthn::ceremony::WebAuthnAuthenticationVerifyResponse;
use crate::wire::base64::Base64Array;
use crate::wire::instant::WireInstant;
use crate::wire::list::BoundedVec;

pub mod proof;

/// A single-use pairing, good for 5 minutes from when it was made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DeviceLinkStartResponse {
    /// The pairing.
    pub pairing_id: PairingId,
    /// When it ends.
    #[garde(dive)]
    pub expires_at: WireInstant,
}

/// The enrolling application. Its label confers no privileges.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum LinkHost {
    /// A browser, including the installed web app.
    Web,
    /// The native phone app.
    #[serde(rename = "iPhone")]
    Iphone,
    /// The service on another computer.
    Desktop,
}

/// The proposed recipient of a grant. The caller comes only from the authenticated sign-in.
pub type LinkRecipient = crate::channel::PeerId;

/// The recipient's evidence of an earlier enrollment of this computer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum LinkPredecessor {
    /// The exact addition retained after signing in.
    Retained {
        /// The hash in this computer's verified history.
        addition: TrustStatementHash,
    },
    /// The very first peer link was removed before this computer received its history.
    Unclaimed {
        /// The original installed signing key.
        identity_key: MachineIdentityKey,
        /// The original installed channel key.
        channel_key: ChannelPublicKey,
    },
}

/// The new device's half of the link: its keys, its name and platform, and a SHA-256 HMAC under
/// the link's secret, which never reaches the control plane.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DeviceLinkRedeemRequest {
    /// The pairing.
    pub pairing_id: PairingId,
    /// The new installation's proposed identity.
    pub recipient: LinkRecipient,
    /// Only a returning computer names the exact addition whose keys were removed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "LinkPredecessor")]
    pub previous_enrollment: Option<LinkPredecessor>,
    /// Which app is enrolling.
    pub kind: LinkHost,
    /// The device's identity key.
    pub identity_key: IdentityPublicKey,
    /// The device's channel key.
    pub channel_key: ChannelPublicKey,
    /// The device's name.
    pub name: TrustName,
    /// The device's platform.
    pub platform: PlatformDescription,
    /// The device's app version.
    pub app_version: AppVersion,
    /// The linking proof, a SHA-256 HMAC: 32 bytes.
    pub mac: Base64Array<32>,
}

/// One machine key the linking side trusts, which the six digits bind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrustedMachineKey {
    /// The machine.
    pub machine_id: MachineId,
    /// Its identity key.
    pub identity_key: MachineIdentityKey,
}

/// What the new device needs to show the six digits: the linking side's name and key, and the
/// machine keys it trusts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DeviceLinkRedeemResponse {
    /// The linking side's name.
    pub linking_name: TrustName,
    /// The linking side's identity key.
    pub linking_key: IdentityPublicKey,
    /// Every active machine key. A linked device can remain after the last removal.
    pub machine_keys: BoundedVec<TrustedMachineKey, 0, { usize::MAX }>,
}

/// Read by the sign-in that opened the pairing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DeviceLinkReadRequest {
    /// The pairing.
    pub pairing_id: PairingId,
}

/// What the original sign-in needs to check the proof and sign at this exact head.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum DeviceLinkPending {
    /// The other installation has not answered yet.
    Waiting {},
    /// A single proposal, held unchanged until confirmation or cancellation.
    Redeemed {
        /// What the new installation sent.
        proposal: Box<DeviceLinkRedeemRequest>,
        /// The thumbprint of the key that proved possession.
        proof_key_thumbprint: OAuth32ByteValue,
        /// The active machine keys in comparison order.
        machine_keys: BoundedVec<TrustedMachineKey, 0, { usize::MAX }>,
        /// The predecessor the original sign-in must verify before signing.
        statement_head: TrustStatementHash,
    },
}

/// Exactly one of the two enrollments that a link can authorize.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
pub enum LinkStatement {
    /// A browser or phone.
    Device(#[garde(dive)] DeviceLinkedStatement),
    /// A computer running a service.
    Machine(#[garde(dive)] MachineAddedStatement),
}

impl LinkStatement {
    /// The enrollment and predecessor must be exactly the ones the two peers compared.
    pub fn matches_proposal(
        &self,
        request: &DeviceLinkRedeemRequest,
        head: &TrustStatementHash,
    ) -> bool {
        match (self, &request.recipient, &request.identity_key) {
            (LinkStatement::Device(device), LinkRecipient::Device { device_id }, key) => {
                &device.previous_hash == head
                    && &device.device_id == device_id
                    && &device.identity_key == key
                    && device.channel_key == request.channel_key
                    && device.name == request.name
                    && device.platform == request.platform
            }
            (
                LinkStatement::Machine(machine),
                LinkRecipient::Machine { machine_id },
                IdentityPublicKey::Ed25519 { public_key },
            ) => {
                let MachineIdentityKey::Ed25519 { public_key: key } = &machine.identity_key;
                machine.previous_hash.as_ref() == Some(head)
                    && &machine.machine_id == machine_id
                    && key == public_key
                    && machine.channel_key == request.channel_key
                    && machine.name == request.name
            }
            _ => false,
        }
    }
}

/// `It matches` signs the enrollment for this pairing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DeviceLinkConfirmRequest {
    /// The pairing.
    pub pairing_id: PairingId,
    /// The statement.
    #[garde(dive)]
    pub statement: LinkStatement,
}

/// `Cancel`, or `It doesn't match`: the pairing ends and nothing is linked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DeviceLinkCancelRequest {
    /// The pairing.
    pub pairing_id: PairingId,
}

/// Only the key that redeemed the link can claim its grant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DeviceLinkClaimRequest {
    /// The pairing.
    pub pairing_id: PairingId,
}

/// The outcome for the new installation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum DeviceLinkClaimResponse {
    /// Confirmation is still pending.
    Waiting {},
    /// The installation must verify the signed enrollment against its own keys.
    Linked {
        /// The signed enrollment committed by the original sign-in.
        #[garde(dive)]
        statement: Box<LinkStatement>,
        /// The account and its proof-bound sign-in.
        grant: Box<WebAuthnAuthenticationVerifyResponse>,
    },
}
