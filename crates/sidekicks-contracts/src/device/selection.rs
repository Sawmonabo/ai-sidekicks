//! Local choices. The service supplies the statement, proof and signer.
//! A card is selected at the verified statement head that supplied the list.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::PairingId;
use crate::machine::id::MachineId;
use crate::trust_statement::{DeviceId, PlatformDescription, TrustName, TrustStatementHash};
use crate::wire::instant::WireInstant;
use crate::wire::text::pattern_text;

pattern_text! {
    /// The six ASCII digits shown on both devices, before grouping for display.
    pub struct LinkDigits("^[0-9]{6}$") redacted;
    /// An HTTPS link carrying a one-time secret in the fragment only.
    pub struct LinkAddress("^https://[^/?#@]+/#/link/[A-Za-z0-9_-]+/[A-Za-z0-9_-]{43}$") redacted;
}

/// What to display while the new device opens the link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StartedLink {
    /// This single-use pairing.
    pub pairing_id: PairingId,
    /// When the comparison expires.
    pub expires_at: WireInstant,
    /// Shown as text and a scan code. Never sent to the relay.
    pub url: LinkAddress,
}

/// The initiating machine alone verifies the proposal and calculates the comparison.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum LinkComparison {
    /// No proposal arrived before the end of this bounded read.
    Waiting {},
    /// Show these facts and ask whether both screens show these digits.
    Ready {
        /// Name supplied by the new client.
        name: TrustName,
        /// Platform supplied by the new client.
        platform: PlatformDescription,
        /// The comparison on this computer.
        digits: LinkDigits,
    },
}

/// A positive decision about the proposal shown on this machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ConfirmLink {
    /// Pairing whose proposal was displayed.
    pub pairing_id: PairingId,
    /// The displayed digits. Never sent to the relay.
    pub digits: LinkDigits,
}

/// Change the name shown for one active device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct RenameDevice {
    /// Selected device.
    pub device_id: DeviceId,
    /// New name.
    pub name: TrustName,
    /// The displayed list's verified head.
    pub statement_head: TrustStatementHash,
}

/// End access for one active device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct RevokeDevice {
    /// Selected device.
    pub device_id: DeviceId,
    /// The displayed list's verified head.
    pub statement_head: TrustStatementHash,
}

/// Change the name shown for one computer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct RenameMachine {
    /// Selected computer.
    pub machine_id: MachineId,
    /// New name.
    pub name: TrustName,
    /// The displayed list's verified head.
    pub statement_head: TrustStatementHash,
}

/// Remove the selected enrollment, even when its computer is offline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct RemoveMachine {
    /// Selected computer.
    pub machine_id: MachineId,
    /// The displayed list's verified head.
    pub statement_head: TrustStatementHash,
}

/// Select an enrollment to turn off from another computer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DisableMachine {
    /// Selected computer.
    pub machine_id: MachineId,
    /// The displayed list's verified head.
    pub statement_head: TrustStatementHash,
}
