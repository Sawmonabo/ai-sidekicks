//! A signed control-plane request for one relay socket. The caller is the authenticated
//! machine or device of the grant and never a value supplied in the request.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Hostname, forwarding};
use crate::machine::id::MachineId;
use crate::method::methods;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;
use crate::wire::text::{FreeFormText, pattern_text};
use crate::wire::{literal, present};

ts_constants! {
    /// Public upgrade path followed by the caller and machine's URL-safe assertion.
    pub const RELAY_CONNECT_PATH: &str = "/relay.connect/";
    /// First WebSocket subprotocol value and the only value the server echoes.
    pub const RELAY_SUBPROTOCOL: &str = "paseto-v4";
    /// Lifetime of an issued relay token in seconds.
    pub const RELAY_TOKEN_SECONDS: u64 = 300;
    /// Maximum wait for the WebSocket upgrade within the token's lifetime.
    pub const RELAY_UPGRADE_SECONDS: u64 = 10;
    /// Maximum wait for the relay to answer a network change probe.
    pub const RELAY_NETWORK_PONG_SECONDS: u64 = 5;
    /// Bytes from the machine id's SHA-256 digest in its delegated DNS label.
    RELAY_MACHINE_LABEL_BYTES = crate::machine::zone::LABEL_BYTES;
    /// Longest relay domain which can delegate a machine zone.
    RELAY_DOMAIN_MAX_LEN = crate::machine::zone::RELAY_DOMAIN_MAX_LEN;
    /// Text sent over an otherwise idle WebSocket.
    RELAY_PING = forwarding::PING;
    /// Text the forwarding service returns without waking the machine.
    RELAY_PONG = forwarding::PONG;
    /// Seconds of idle sending before the next keepalive.
    RELAY_IDLE_SECONDS = forwarding::IDLE_SECONDS;
    /// Seconds without reachability evidence before the relay connection expires.
    RELAY_SILENCE_SECONDS = forwarding::SILENCE_SECONDS;
    /// The machine changed forwarding objects.
    RELAY_MOVED = forwarding::MOVED;
    /// A newer connection displaced this one.
    RELAY_DISPLACED = forwarding::DISPLACED;
    /// The issuer reports a permission change. Recheck before changing local settings.
    RELAY_PERMISSION_CHANGED = forwarding::PERMISSION_CHANGED;
    /// The machine closed the device's channel with a wire refusal.
    RELAY_CHANNEL_REFUSED = forwarding::CHANNEL_REFUSED;
    /// The refusal codes a device may accept on that close.
    RELAY_CHANNEL_REFUSALS = forwarding::CHANNEL_REFUSALS;
}

pattern_text! {
    /// A short-lived signed credential used only at the WebSocket upgrade.
    pub struct RelayConnectionToken("^v4\\.public\\.[A-Za-z0-9_-]+$", max = 4096) redacted;
}

literal! {
    /// The ordered relay transport this build can select.
    pub enum RelayTransport = const "websocket";
}

/// The target and ordered transports offered by this caller.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct RelayNegotiationRequest {
    /// The registration to reach, or this computer's own for its listening socket.
    pub machine_id: MachineId,
    /// Future transport names can accompany a transport the server recognizes.
    pub transport_preferences: BoundedVec<FreeFormText<64>, 1, 16>,
}

/// One answer to one negotiation. Use neither token nor endpoint on a later connection.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct RelayNegotiationResponse {
    /// A WSS endpoint on the control plane's origin.
    pub relay_endpoint: FreeFormText<4096>,
    /// The routing name on the Workers relay. The single-process relay omits this.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    #[schemars(with = "FreeFormText<512>")]
    pub forwarding_object: Option<FreeFormText<512>>,
    /// The exact shared-port DNS zone, only for an enabled machine on a delegated relay.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    #[schemars(with = "Hostname")]
    pub web_port_zone: Option<Hostname>,
    /// The direct path's STUN server, as host:port.
    pub stun_address: FreeFormText<512>,
    /// The ordered transport selected from the offer.
    pub transport_protocol: RelayTransport,
    /// An account-issued token for this caller and machine.
    pub connection_token: RelayConnectionToken,
    /// Time until expiry, in seconds.
    pub ttl: SafeInt<1>,
}

methods! {
    /// Signed control-plane operations, separate from local relay controls.
    pub const RELAY_CONTROL_PLANE_METHOD_DESCRIPTORS = [
        /// Issue a credential bound to the signed-in caller and requested machine.
        RelayNegotiate = mutation "relay.negotiate" {
            mutating: true,
            params: RelayNegotiationRequest,
            result: RelayNegotiationResponse,
            refusals: [
                MachineKeyChanged,
                MachinePermissionDenied,
                MachineRemoteControlOff,
                RelayConnectionFailed,
            ],
        },
    ];
}

/// The signed transport contract, outside the local IPC registry.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "relay/negotiation",
    doc: "Signed relay negotiation and the live WebSocket's control messages.",
    definitions: &[
        Definition::read::<RelayConnectionToken>(),
        Definition::read::<RelayNegotiationRequest>(),
        Definition::read::<RelayNegotiationResponse>().checked(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&RELAY_CONTROL_PLANE_METHOD_DESCRIPTORS],
};

impl RelayNegotiationRequest {
    /// The offer for a machine's single outbound socket.
    pub fn websocket(machine_id: MachineId) -> Self {
        let name =
            FreeFormText::new(RelayTransport::TEXT.to_owned()).expect("a short transport name");
        Self {
            machine_id,
            transport_preferences: BoundedVec::new(vec![name]).expect("a single transport"),
        }
    }
}
