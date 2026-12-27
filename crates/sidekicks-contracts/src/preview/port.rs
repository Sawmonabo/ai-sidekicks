//! The ports a machine shares with the person's other devices: the shared list, the forward to one
//! port, the web address a browser tab opens it at, and the refusals that guard them. The
//! machine forwards only listed ports, and only to its own loopback.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::internal::branded::branded_uuid_id;
use crate::jsonrpc::refusal::RefusalCode;
use crate::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::web_address::HttpsAddress;
use crate::wire::True;
use crate::wire::attachment::Bytes;
use crate::wire::instant::WireInstant;
use crate::wire::integer::{Port, SafeInt};
use crate::wire::text::{NonEmptyText, pattern_text};

/// Bytes to read at once on either socket. The tunnel window spans multiple reads.
pub const PORT_TUNNEL_CHUNK: usize = 16 * 1024;

/// The details both port refusals carry: the port the request named.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreviewPortRefusalDetails {
    /// The port.
    pub port: Port,
}

/// One shared port with what the machine knows of it: the framework discovery named, `null` where
/// it named none, and whether anything listens on it yet. A port may be shared before its server
/// starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewSharedPort {
    /// The port.
    pub port: Port,
    /// Bound localhost port on a receiving desktop. Only the local service adds this.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Port")]
    pub local_port: Option<Port>,
    /// The framework discovery named.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<NonEmptyText>")]
    pub framework: Option<NonEmptyText>,
    /// Whether anything listens on it.
    pub listening: bool,
    /// When it was shared.
    #[garde(dive)]
    pub added_at: WireInstant,
}

/// One frame of the shared-ports list: every shared port, in the order they were added. The stream
/// sends the newest list once the reader has room, never a queue of the lists between.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreviewPortShareListFrame {
    /// The shared ports.
    #[garde(dive)]
    pub ports: Vec<PreviewSharedPort>,
}

/// Names one port to share, stop sharing or forward.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPortRequest {
    /// The port.
    pub port: Port,
}

/// The port now shared, and when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPortShareAddResponse {
    /// The port.
    pub port: Port,
    /// When it was shared.
    #[garde(dive)]
    pub added_at: WireInstant,
}

/// The port is no longer shared and every forward open on it is closed. Removing a port that is
/// not shared answers the same.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPortShareRemoveResponse {
    /// The port.
    pub port: Port,
    /// Always `true`.
    pub removed: True,
}

pattern_text! {
    /// The serialized path, query and fragment. Only the machine supplies the origin.
    pub struct PreviewPortPath("^/[!-~]*$", max = super::page::PREVIEW_ADDRESS_MAX_LEN) redacted;
}

/// Open the shared port at its root, or retain a link into the same development server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPortTicketIssueRequest {
    /// The shared port.
    pub port: Port,
    /// Kept on the machine until redemption, never embedded in the ticket.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PreviewPortPath")]
    pub path: Option<PreviewPortPath>,
}

/// The shared port's own web address for a browser tab, carrying a one-time ticket good for 60
/// seconds that the machine trades for a cookie scoped to the address.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPortTicketIssueResponse {
    /// The address, always `https:`.
    pub address: HttpsAddress<{ usize::MAX }>,
}

impl std::fmt::Debug for PreviewPortTicketIssueResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreviewPortTicketIssueResponse")
            .finish_non_exhaustive()
    }
}

branded_uuid_id! {
    /// One live shared-port connection, retained across a change of transport.
    PortTunnelId
}

/// A port forward whose socket remains open on this machine.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPortTunnelRequest {
    /// The connection to end.
    pub tunnel_id: PortTunnelId,
}

/// Resume after delivering this many bytes to the connecting application's socket.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPortTunnelOffset {
    /// The existing connection, on the same device or machine link.
    pub tunnel_id: PortTunnelId,
    /// The next byte the caller needs.
    pub received_offset: SafeInt<0>,
}

/// The return stream and the position at which the caller should continue writing.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPortTunnelOpened {
    /// This transport's stream.
    pub subscription_id: SubscriptionId,
    /// The connection held until closed or the reconnect grace expires.
    pub tunnel_id: PortTunnelId,
    /// Bytes written to the server. FIN does not advance the offset.
    pub received_offset: SafeInt<0>,
}

/// The next bytes from the server, in order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPortTunnelFrame {
    /// First byte in this attachment.
    pub offset: SafeInt<0>,
    /// Empty for the end of the server's output. Client input can continue.
    pub bytes: Bytes<0, PORT_TUNNEL_WINDOW>,
}

/// Cumulative receipt, optionally with the next attachment to write to the server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPortTunnelWriteRequest {
    /// The connection on this transport.
    pub tunnel_id: PortTunnelId,
    /// Bytes written to the client so the machine can release its replay buffer.
    pub received_offset: SafeInt<0>,
    /// First byte of the attachment. Ignored for a receipt alone.
    pub offset: SafeInt<0>,
    /// Absent for a receipt alone. An empty attachment ends the client's output.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Bytes<0, PORT_TUNNEL_WINDOW>")]
    pub bytes: Option<Bytes<0, PORT_TUNNEL_WINDOW>>,
}

/// The commit point for the client's replay buffer.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPortTunnelWriteResponse {
    /// Bytes written to the server, including earlier writes.
    pub received_offset: SafeInt<0>,
}

methods! {
    /// The `preview.port*` methods the daemon answers.
    pub const PREVIEW_PORT_METHOD_DESCRIPTORS = [
        /// Streams the machine's shared ports; the list is the machine's, so the request names
        /// nothing.
        PreviewPortShareSubscribe = subscription "preview.portShare.subscribe" {
            mutating: false,
            params: EmptyPayload,
            result: SubscribeAcknowledgmentResponse,
            emission: PreviewPortShareListFrame,
            refusals: [],
        },
        /// Shares a port.
        PreviewPortShareAdd = mutation "preview.portShare.add" {
            mutating: true,
            params: PreviewPortRequest,
            result: PreviewPortShareAddResponse,
            refusals: [PreviewPortShareAlreadyExists],
        },
        /// Stops sharing a port.
        PreviewPortShareRemove = mutation "preview.portShare.remove" {
            mutating: true,
            params: PreviewPortRequest,
            result: PreviewPortShareRemoveResponse,
            refusals: [],
        },
        /// Opens one connection to the shared port on this machine's loopback.
        PreviewPortTunnelOpen = subscription "preview.portTunnel.open" {
            mutating: true,
            params: PreviewPortRequest,
            result: PreviewPortTunnelOpened,
            emission: PreviewPortTunnelFrame,
            refusals: [
                PreviewPortNotShared, PreviewPortUnreachable, PreviewPortTunnelClosed,
                ConnectionSubscriptionLimitReached,
            ],
        },
        /// Continues the same socket on the same linked caller's new transport.
        PreviewPortTunnelResume = subscription "preview.portTunnel.resume" {
            mutating: true,
            params: PreviewPortTunnelOffset,
            result: PreviewPortTunnelOpened,
            emission: PreviewPortTunnelFrame,
            refusals: [PreviewPortTunnelClosed, PreviewPortTunnelOffsetInvalid],
        },
        /// Acknowledges output and optionally writes input to a port connection.
        PreviewPortTunnelWrite = mutation "preview.portTunnel.write" {
            mutating: true,
            params: PreviewPortTunnelWriteRequest,
            result: PreviewPortTunnelWriteResponse,
            refusals: [PreviewPortTunnelClosed, PreviewPortTunnelOffsetInvalid],
        },
        /// Ends both directions of the connection.
        PreviewPortTunnelClose = mutation "preview.portTunnel.close" {
            mutating: true,
            params: PreviewPortTunnelRequest,
            result: EmptyPayload,
            refusals: [PreviewPortTunnelClosed],
        },
        /// Issues a shared port's web address with its ticket.
        PreviewPortTicketIssue = mutation "preview.portTicket.issue" {
            mutating: true,
            params: PreviewPortTicketIssueRequest,
            result: PreviewPortTicketIssueResponse,
            refusals: [
                AuthCallerRefused, PreviewPortNotShared, PreviewPortUnreachable,
                PreviewPortTunnelClosed, ConnectionSubscriptionLimitReached,
            ],
        },
    ];
}

ts_constants! {
    /// The machine consumes a one-use web ticket at this path prefix.
    pub const PREVIEW_PORT_TICKET_PATH: &str = "/.well-known/sidekicks-port/";
    /// Random bytes encoded as lower-case hex in a port ticket.
    pub const PREVIEW_PORT_TICKET_BYTES: usize = 32;
    /// Maximum unacknowledged bytes in each direction on a port connection.
    pub const PORT_TUNNEL_WINDOW: usize = 256 * 1024;
    /// Time after a transport loss to resume a tunnel on another connection.
    pub const PORT_TUNNEL_GRACE_SECONDS: u64 = 30;
    /// Nothing accepted the connection on the listed port.
    PREVIEW_PORT_UNREACHABLE_CODE = RefusalCode::PreviewPortUnreachable;
    /// This caller can no longer use the requested connection.
    PREVIEW_PORT_TUNNEL_CLOSED_CODE = RefusalCode::PreviewPortTunnelClosed;
    /// The requested byte position is outside the retained data.
    PREVIEW_PORT_TUNNEL_OFFSET_INVALID_CODE = RefusalCode::PreviewPortTunnelOffsetInvalid;
    /// A port added to the shared list that is on it already; nothing changes.
    PREVIEW_PORT_SHARE_ALREADY_EXISTS_CODE = RefusalCode::PreviewPortShareAlreadyExists;
    /// A forward or a web ticket asked for a port that is not on the shared list.
    PREVIEW_PORT_NOT_SHARED_CODE = RefusalCode::PreviewPortNotShared;
}

/// The TypeScript module of the shared ports.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "preview/port",
    doc: "The ports a machine shares with the person's other devices, and the `preview.port*` \
          methods.",
    definitions: &[
        Definition::read::<PreviewPortRefusalDetails>(),
        Definition::read::<PreviewSharedPort>(),
        Definition::read::<PreviewPortShareListFrame>(),
        Definition::read::<PreviewPortRequest>(),
        Definition::read::<PreviewPortShareAddResponse>(),
        Definition::read::<PreviewPortShareRemoveResponse>(),
        Definition::read::<PortTunnelId>(),
        Definition::read::<PreviewPortTunnelRequest>(),
        Definition::read::<PreviewPortTunnelOffset>(),
        Definition::read::<PreviewPortTunnelOpened>(),
        Definition::read::<PreviewPortTunnelFrame>(),
        Definition::read::<PreviewPortTunnelWriteRequest>(),
        Definition::read::<PreviewPortTunnelWriteResponse>(),
        Definition::read::<PreviewPortPath>(),
        Definition::read::<PreviewPortTicketIssueRequest>(),
        Definition::read::<PreviewPortTicketIssueResponse>().checked(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&PREVIEW_PORT_METHOD_DESCRIPTORS],
};
