//! The channel's opening frames and carrier controls. A profile is one full Noise protocol
//! name. Both ends put the offer and answer, byte for byte, into the
//! handshake prologue, so a relay that dropped or reordered a profile fails the handshake on both
//! ends rather than settling on another.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{FromRepr, VariantArray};

use crate::machine::id::MachineId;
use crate::trust_statement::DeviceId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::integer::SafeInt;
use crate::wire::list::{ListKey, UniqueList};
use crate::wire::text::pattern_text;

pub mod direct_path;

ts_constants! {
    /// The channel frame format this build speaks.
    pub const CHANNEL_VERSION: u64 = 1;
    /// The profiles this build runs, in order of preference.
    CHANNEL_PROFILES = ChannelProfile::VARIANTS;
    /// Maximum bytes in one whole carrier message, including any seal.
    pub const CHANNEL_MESSAGE_BYTES: usize = 65_535;
    /// Bytes the Noise transport adds to a plaintext frame.
    pub const CHANNEL_TAG_BYTES: usize = 16;
    /// Seconds between fresh KK handshakes on each open carrier.
    pub const CHANNEL_REKEY_SECONDS: u64 = 600;
    /// The initial handshake message's prefix.
    CHANNEL_HANDSHAKE = ChannelKind::Handshake as u8;
    /// The prefix of a fresh KK message sealed under the current keys.
    CHANNEL_REKEY = ChannelKind::Rekey as u8;
    /// The entire plaintext of a sealed cut-over.
    CHANNEL_CUT_OVER = ChannelKind::CutOver as u8;
}

/// The longest profile: the Noise specification caps a protocol name at 255 bytes.
const NOISE_PROTOCOL_NAME_MAX_LEN: usize = 255;
/// The most profiles an offer names: a device offers only what it runs.
const CHANNEL_OFFER_MAX_PROFILES: usize = 16;

/// Channel control bytes outside the lane codec. Only the initial handshake is unsealed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromRepr)]
#[repr(u8)]
pub enum ChannelKind {
    /// A KK message before transport keys exist.
    Handshake = 0x00,
    /// A new KK exchange inside the current transport.
    Rekey = 0x80,
    /// The sender's final lane boundary on the relay.
    CutOver = 0x81,
}

/// The link that authenticates one end of a channel. A desktop connects under its machine
/// registration. A linked web client or phone uses its device registration.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum PeerId {
    /// A linked client.
    Device {
        /// Its link in the account's verified chain.
        device_id: DeviceId,
    },
    /// A computer on this account.
    Machine {
        /// Its registration in the account's verified chain.
        machine_id: MachineId,
    },
}

// The protocol name on the wire is also the exact name passed to the Noise implementation.
macro_rules! profiles {
    ($(#[doc = $doc:literal] $variant:ident = $name:literal,)+) => {
        /// One profile this build runs.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema,
                 VariantArray)]
        pub enum ChannelProfile {
            $(#[doc = $doc] #[serde(rename = $name)] $variant,)+
        }

        impl ChannelProfile {
            /// The full Noise protocol name.
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }
        }
    };
}

profiles! {
    /// Noise KK over X25519, AES-256-GCM and SHA-256.
    KkAesGcmSha256 = "Noise_KK_25519_AESGCM_SHA256",
    /// Noise KK over X25519, ChaCha20-Poly1305 and SHA-256.
    KkChaChaPolySha256 = "Noise_KK_25519_ChaChaPoly_SHA256",
}

pattern_text! {
    /// A Noise protocol name, which a device may offer whether or not this build runs it.
    pub struct NoiseProtocolName(
        "^Noise_[A-Za-z0-9+]+_[A-Za-z0-9+]+_[A-Za-z0-9+]+_[A-Za-z0-9+]+$",
        max = NOISE_PROTOCOL_NAME_MAX_LEN
    );
}

/// The connection's first frame: every profile the device runs, in its order of preference, each
/// once. A profile this build does not know is still a valid offer, which an older machine skips.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChannelOffer {
    /// The channel frame format the device speaks.
    #[garde(skip)]
    pub channel_version: SafeInt<1>,
    /// The profiles, in the device's order of preference.
    #[garde(dive)]
    pub profiles: UniqueList<NoiseProtocolName, 1, CHANNEL_OFFER_MAX_PROFILES>,
}

/// The machine's answer: the first offered profile it also runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
pub struct ChannelAnswer {
    /// The profile both ends run.
    #[garde(skip)]
    pub profile: ChannelProfile,
}

/// The TypeScript module of the channel's opening frames.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "channel",
    doc: "The channel's profile offer, answer, message limits and carrier controls.",
    definitions: &[
        Definition::read::<PeerId>(),
        Definition::read::<ChannelProfile>(),
        Definition::read::<NoiseProtocolName>(),
        Definition::read::<ChannelOffer>(),
        Definition::read::<ChannelAnswer>().checked(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};

impl ChannelOffer {
    /// The offer sent by this build, in preference order.
    pub fn supported() -> Self {
        let names = ChannelProfile::VARIANTS.iter().map(|profile| {
            NoiseProtocolName::new(profile.name().to_owned())
                .expect("each supported profile has a valid Noise name")
        });
        Self {
            channel_version: SafeInt::new(CHANNEL_VERSION).expect("a positive channel version"),
            profiles: UniqueList::new(names.collect()).expect("one to sixteen supported profiles"),
        }
    }

    /// The peer's first mutual profile, or none for an incompatible version or profile set.
    pub fn answer(&self) -> Option<ChannelAnswer> {
        if self.channel_version.get() != CHANNEL_VERSION {
            return None;
        }
        self.profiles.as_slice().iter().find_map(|offered| {
            ChannelProfile::VARIANTS
                .iter()
                .copied()
                .find(|profile| profile.name() == offered.as_str())
                .map(|profile| ChannelAnswer { profile })
        })
    }
}

impl ListKey for NoiseProtocolName {
    type Key = Self;

    fn list_key(&self) -> Self {
        self.clone()
    }

    // A protocol name carries no rule its read does not hold.
    fn validate_item(&self, _parent: &mut dyn FnMut() -> garde::Path, _report: &mut garde::Report) {
    }
}
