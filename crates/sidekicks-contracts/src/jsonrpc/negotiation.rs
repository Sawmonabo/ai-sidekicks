//! The `connection.initialize` handshake shared by the daemon and its clients. A protocol version
//! is an ISO 8601 `YYYY-MM-DD` date, so text order is chronological.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::jsonrpc::refusal::RefusalCode;
use crate::method::{Method, MethodDescriptor, ProcedureType};
use crate::schema::received_check;
use crate::trust_statement::DeviceId;
use crate::typescript::{Definition, TypeName, TypeScriptModule, ts_constants};
use crate::wire;
use crate::wire::attachment::check_received;
use crate::wire::list::BoundedVec;
use crate::wire::name::is_wire_name;
use crate::wire::text::{BoundedText, pattern_text};

ts_constants! {
    /// The JSON-RPC method name of the negotiation handshake.
    pub const CONNECTION_INITIALIZE_METHOD: &str = "connection.initialize";
    /// How long a connecting client waits for the service's handshake reply.
    pub const HANDSHAKE_DEADLINE_MS: u64 = 10_000;
    /// The window to reopen a lost link for pending calls.
    pub const LINK_REOPEN_WINDOW_MS: u64 = 120_000;
    /// The longest a free-form negotiation string (`clientId`, a capability tag) may be.
    pub const NEGOTIATION_FIELD_MAX_LEN: usize = 256;
    /// The most entries any protocol-version or capability list in the handshake may carry.
    pub const SUPPORTED_PROTOCOLS_MAX_LEN: usize = 32;
    /// The protocol version this build speaks: the version a client offers in
    /// `connection.initialize`, and the newest one the daemon accepts.
    pub const CURRENT_PROTOCOL_VERSION: &str = "2026-05-01";
    /// The protocol versions this build speaks, newest last: its own, and the one before it once a
    /// release has shipped one. The daemon accepts exactly these, and a client offers exactly
    /// these in `connection.initialize`.
    pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[CURRENT_PROTOCOL_VERSION];
    /// Ack reason: the client is too old for the daemon.
    NEGOTIATION_REASON_FLOOR_EXCEEDED = NegotiationIncompatibleReason::FloorExceeded;
    /// Ack reason: the client is too new for the daemon.
    NEGOTIATION_REASON_CEILING_EXCEEDED = NegotiationIncompatibleReason::CeilingExceeded;
    /// Ack reason: this connection already completed a handshake.
    NEGOTIATION_REASON_HANDSHAKE_ALREADY_COMPLETED =
        NegotiationIncompatibleReason::HandshakeAlreadyCompleted;
    /// The refusal of a mutating call on a connection whose handshake answered
    /// `compatible: false`.
    CONNECTION_VERSION_MISMATCH_CODE = RefusalCode::ConnectionVersionMismatch;
    /// The refusal of every call on a connection whose `connection.initialize` carried no session
    /// token or the wrong one, the `connection.initialize` itself included.
    AUTH_TOKEN_INVALID_CODE = RefusalCode::AuthTokenInvalid;
    /// The refusal of every call, whatever token it carried, on a connection opened by a process
    /// the daemon started outside the person's terminals, or one the system could not name or
    /// trace to its first process.
    AUTH_CALLER_REFUSED_CODE = RefusalCode::AuthCallerRefused;
}

pattern_text! {
    /// A protocol version: a `YYYY-MM-DD` date.
    pub struct ProtocolVersion("^[0-9]{4}-[0-9]{2}-[0-9]{2}$");
}

/// A non-empty free-form negotiation string.
pub type NegotiationText = BoundedText<1, NEGOTIATION_FIELD_MAX_LEN>;

/// The `connection.initialize` request, the first call on a connection: the client's preferred
/// version, its full supported set (by default `[protocolVersion]`) and the session token
/// when local admission requires one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ConnectionInitializeRequest {
    /// The client's preferred version.
    pub protocol_version: ProtocolVersion,
    /// Every version the client speaks.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "BoundedVec<ProtocolVersion, 1, SUPPORTED_PROTOCOLS_MAX_LEN>")]
    pub supported_protocols: Option<BoundedVec<ProtocolVersion, 1, SUPPORTED_PROTOCOLS_MAX_LEN>>,
    /// The client's name for itself.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "NegotiationText")]
    pub client_id: Option<NegotiationText>,
    /// Local clients present the token for this daemon start unless admitted by signature.
    /// An authenticated remote channel must omit it. A violation returns `auth.token.invalid`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "NegotiationText")]
    pub session_token: Option<NegotiationText>,
    /// The capability tags the client offers.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "BoundedVec<NegotiationText, 0, SUPPORTED_PROTOCOLS_MAX_LEN>")]
    pub capabilities: Option<BoundedVec<NegotiationText, 0, SUPPORTED_PROTOCOLS_MAX_LEN>>,
}

/// Why a handshake is incompatible. It rides in the ack, which is a successful response, not as a
/// JSON-RPC error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum NegotiationIncompatibleReason {
    /// The client is too old.
    #[serde(rename = "connection.version.floorExceeded")]
    FloorExceeded,
    /// The client is too new.
    #[serde(rename = "connection.version.ceilingExceeded")]
    CeilingExceeded,
    /// A second handshake arrived on the connection.
    #[serde(rename = "connection.handshake.alreadyCompleted")]
    HandshakeAlreadyCompleted,
}

/// The `connection.initialize` result. When `compatible` is false only read-only calls are allowed,
/// and `protocolVersion` is the daemon's newest; `reason` and `daemonSupportedProtocols` appear
/// only on an incompatible first handshake.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ConnectionInitializeResponse {
    /// Whether the client and the daemon share a version.
    pub compatible: bool,
    /// The negotiated version, or the daemon's newest when incompatible.
    pub protocol_version: ProtocolVersion,
    /// The connecting device's own id; for a local connection, the service's own.
    pub device_id: DeviceId,
    /// Why the handshake is incompatible.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "NegotiationIncompatibleReason")]
    pub reason: Option<NegotiationIncompatibleReason>,
    /// The capability tags the daemon offers.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "BoundedVec<NegotiationText, 0, SUPPORTED_PROTOCOLS_MAX_LEN>")]
    pub server_capabilities: Option<BoundedVec<NegotiationText, 0, SUPPORTED_PROTOCOLS_MAX_LEN>>,
    /// Every version the daemon speaks, on an incompatible first handshake.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "BoundedVec<ProtocolVersion, 0, SUPPORTED_PROTOCOLS_MAX_LEN>")]
    pub daemon_supported_protocols:
        Option<BoundedVec<ProtocolVersion, 0, SUPPORTED_PROTOCOLS_MAX_LEN>>,
}

/// `connection.initialize` as a method the daemon answers, outside every method table: a read, so
/// the version gate never refuses it, answering a wrong or missing token, a refused caller, or a
/// service still repairing its database file.
#[derive(Clone, Copy, Debug)]
pub struct DaemonHandshake;

const _: () = assert!(
    is_wire_name(CONNECTION_INITIALIZE_METHOD),
    "the handshake method is not a wire name",
);

impl Method for DaemonHandshake {
    type Params = ConnectionInitializeRequest;
    type Result = ConnectionInitializeResponse;
    const DESCRIPTOR: MethodDescriptor = MethodDescriptor {
        method: CONNECTION_INITIALIZE_METHOD,
        procedure_type: ProcedureType::Query,
        is_mutating: false,
        params: TypeName::of::<ConnectionInitializeRequest>(),
        result: TypeName::of::<ConnectionInitializeResponse>(),
        emission: None,
        refusals: &[
            RefusalCode::AuthTokenInvalid,
            RefusalCode::AuthCallerRefused,
            RefusalCode::DaemonRepairing,
        ],
        received_check: received_check::<ConnectionInitializeRequest>,
        check_params: check_received::<ConnectionInitializeRequest>,
        keyed: false,
        takes_call_slot: true,
    };
}

/// The TypeScript module of the handshake.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "jsonrpc/negotiation",
    doc: "The `connection.initialize` handshake, `ConnectionInitializeRequest` and \
          `ConnectionInitializeResponse`, shared by the daemon and its clients. A \
          `protocolVersion` is an ISO 8601 `YYYY-MM-DD` date, so lexical order is chronological.",
    definitions: &[
        Definition::read::<ProtocolVersion>(),
        Definition::read::<ConnectionInitializeRequest>(),
        Definition::read::<NegotiationIncompatibleReason>(),
        Definition::read::<ConnectionInitializeResponse>().checked(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
