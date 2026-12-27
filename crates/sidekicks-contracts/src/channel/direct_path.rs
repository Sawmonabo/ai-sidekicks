//! Direct-path setup inside the sealed device channel. Each new subscription replaces the
//! previous ICE generation and sends the newest state whenever the channel has credit.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::integer::SafeInt;
use crate::wire::text::FreeFormText;

ts_constants! {
    /// The longest SDP offer or answer for a data channel, in code points.
    pub const CHANNEL_SDP_MAX_LEN: usize = 65_536;
    /// The longest ICE candidate line, in code points.
    pub const CHANNEL_ICE_CANDIDATE_MAX_LEN: usize = 4_096;
}

/// The carrier in use for a device's channel, independent of its relay connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ChannelPath {
    /// Both selected candidates are hosts and the device is on a local subnet.
    DirectLocalNetwork,
    /// A direct connection over any other selected pair.
    DirectInternet,
    /// The relay carries this channel.
    Relay,
}

/// The device's offer for a new direct path or an ICE restart.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ChannelDirectPathSubscribeRequest {
    /// SDP without candidates. Each candidate travels separately under the subscription id.
    pub offer: FreeFormText<CHANNEL_SDP_MAX_LEN>,
}

/// One complete reading of the machine's side of this ICE generation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ChannelDirectPathState {
    /// The machine's SDP answer.
    pub answer: FreeFormText<CHANNEL_SDP_MAX_LEN>,
    /// Every candidate the machine has gathered for this generation so far.
    pub candidates: Vec<FreeFormText<CHANNEL_ICE_CANDIDATE_MAX_LEN>>,
    /// The machine increases this count to ask the device to restart ICE.
    pub restart_requests: SafeInt<0>,
}

/// One candidate from the device. A late candidate for a replaced generation is ignored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ChannelDirectPathCandidateAddRequest {
    /// The subscription opened by the offer.
    pub subscription_id: SubscriptionId,
    /// One ICE candidate line.
    pub candidate: FreeFormText<CHANNEL_ICE_CANDIDATE_MAX_LEN>,
}

methods! {
    /// Setup methods served only on the device channel.
    pub const CHANNEL_DIRECT_PATH_METHOD_DESCRIPTORS = [
        /// Answer the offer and follow the current candidates and restart requests.
        ChannelDirectPathSubscribe = subscription "channel.directPath.subscribe" {
            mutating: false,
            params: ChannelDirectPathSubscribeRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: ChannelDirectPathState,
            refusals: [ChannelDirectPathOfferInvalid, ChannelDirectPathAlreadyDirect],
        },
        /// Add a candidate to this connection only. No machine setting changes.
        ChannelDirectPathCandidateAdd = mutation "channel.directPath.candidate.add" {
            mutating: false,
            params: ChannelDirectPathCandidateAddRequest,
            result: EmptyPayload,
            refusals: [],
        },
    ];
}

/// The TypeScript module for channel paths and direct-path setup.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "channel/direct-path",
    doc: "The current channel path and direct-path setup between a device and a machine.",
    definitions: &[
        Definition::read::<ChannelPath>(),
        Definition::read::<ChannelDirectPathSubscribeRequest>().checked(),
        Definition::read::<ChannelDirectPathState>().checked(),
        Definition::read::<ChannelDirectPathCandidateAddRequest>().checked(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&CHANNEL_DIRECT_PATH_METHOD_DESCRIPTORS],
};
