//! Machine-only operations for tools run by a session on another registered computer.
//! The channel authenticates the source computer. Only the owner resolves its writers.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::jsonrpc::page::{PAGE_MAX_BYTES, fits_one_page};
use crate::method::methods;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule};

pub mod list;
pub mod read;

/// The record and the provider conversation it represented at selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerTarget {
    /// The owner's directory id, never a provider's native text.
    pub session_id: SessionId,
    /// Present when the owner could verify the exact conversation.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionId")]
    pub conversation: Option<SessionId>,
}

/// Local facts for a line, with no home, credentials or transport address.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReportedSession {
    /// Identity to recheck at use.
    pub target: PeerTarget,
    /// Only real names can serve as references, never message previews.
    pub named: bool,
    /// Whether to show the line in the archive.
    pub archived: bool,
    /// The owner's group for this session.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub group: Option<String>,
    /// The same status and preview as on the owner.
    pub line: list::SessionListLine,
}

/// The next page from this computer only.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionPeerListRequest {
    /// Last owner id read, exclusive.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionId")]
    pub after: Option<SessionId>,
}

/// Directory lines by owner id. A partial list must not look exhaustive.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionPeerListResponse {
    /// Session lines that fit one reply.
    #[garde(custom(fits_one_page))]
    #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
    pub sessions: Vec<ReportedSession>,
    /// Continue after the last id.
    pub more: bool,
    /// A provider lookup failed on this computer.
    pub incomplete: bool,
}

/// Read one selected conversation through the same bounded tool reader.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionPeerReadRequest {
    /// The conversation seen on this computer.
    pub target: PeerTarget,
    /// The checked page request. Its session must be the selected owner's id.
    #[garde(dive)]
    pub arguments: read::SessionReadArguments,
}

/// Words for the calling model. Internal faults do not cross this boundary.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum SessionPeerAnswer {
    /// A tool result.
    Answer {
        /// The result to display.
        words: String,
    },
    /// A domain refusal.
    Refused {
        /// The explanation for the caller.
        words: String,
    },
}

methods! {
    /// Authenticated daemon tools. Excluded from routed client calls.
    pub const SESSION_PEER_METHOD_DESCRIPTORS = [
        /// Read a page of the receiving machine's own session directory.
        SessionPeerList = query "session.peer.list" {
            mutating: false,
            params: SessionPeerListRequest,
            result: SessionPeerListResponse,
            refusals: [MachinePermissionDenied],
        },
        /// Read a saved conversation or authorized provider transcript.
        SessionPeerRead = query "session.peer.read" {
            mutating: false,
            params: SessionPeerReadRequest,
            result: SessionPeerAnswer,
            refusals: [MachinePermissionDenied],
        },
    ];
}

/// The channel methods have a separate table from session methods available to clients.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "session/peer",
    doc: "Machine-to-machine session tool requests and results.",
    definitions: &[
        Definition::read::<list::SessionListState>(),
        Definition::read::<list::SessionListLine>(),
        Definition::read::<read::Include>(),
        Definition::read::<read::SessionReadArguments>(),
        Definition::read::<PeerTarget>(),
        Definition::read::<ReportedSession>(),
        Definition::read::<SessionPeerListRequest>(),
        Definition::read::<SessionPeerListResponse>(),
        Definition::read::<SessionPeerReadRequest>(),
        Definition::read::<SessionPeerAnswer>(),
    ],
    constants: &[],
    method_tables: &[&SESSION_PEER_METHOD_DESCRIPTORS],
};
