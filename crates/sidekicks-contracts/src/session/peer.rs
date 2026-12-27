//! Machine-only operations for tools run by a session on another registered computer.
//! The channel authenticates the source computer. Only the owner resolves its writers.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::jsonrpc::page::{PAGE_MAX_BYTES, fits_one_page};
use crate::method::methods;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule};

pub mod ask;
pub mod discovery;
pub mod files;
pub mod list;
pub mod organize;
pub mod read;
pub mod send;
pub mod start;
pub mod stop;
pub mod wait;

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
    /// Only an actual name can address this session. A terminal alias may
    /// differ from the owning app's displayed title.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub route_name: Option<String>,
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

/// A tool whose transcript differs from the answer to the calling model.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum SessionPeerReply {
    /// Two views of the same result.
    Answer {
        /// The full model reply, including its continuation.
        words: String,
        /// The visible lines for the transcript and copy.
        display: String,
    },
    /// Only the calling model can see the declined cursor, hit or output address.
    PositionRefused {
        /// The original refusal from the owner.
        words: String,
    },
    /// A domain refusal.
    Refused {
        /// The explanation for the caller.
        words: String,
    },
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
            result: SessionPeerReply,
            refusals: [MachinePermissionDenied],
        },
        /// Ask a read-only copy on the computer owning the selected session.
        SessionPeerAsk = mutation "session.peer.ask" {
            mutating: true,
            params: ask::SessionPeerAskRequest,
            result: SessionPeerAnswer,
            refusals: [MachinePermissionDenied],
        },
        /// Search only sessions hosted on the authenticated owner.
        SessionPeerSearch = query "session.peer.search" {
            mutating: false,
            params: discovery::SessionPeerSearchRequest,
            result: discovery::SessionPeerSearchResponse,
            refusals: [MachinePermissionDenied],
        },
        /// Report this owner's available session settings.
        SessionPeerOptions = query "session.peer.options" {
            mutating: false,
            params: crate::method_descriptor::EmptyPayload,
            result: discovery::SessionPeerOptionsResponse,
            refusals: [MachinePermissionDenied],
        },
        /// Update a hosted session after resolving every affected link.
        SessionPeerUpdate = mutation "session.peer.update" {
            mutating: true,
            params: organize::SessionPeerUpdateRequest,
            result: SessionPeerAnswer,
            refusals: [MachinePermissionDenied],
        },
        /// Organize hosted sessions in a single project on the owner.
        SessionPeerGroup = mutation "session.peer.group" {
            mutating: true,
            params: organize::SessionPeerGroupRequest,
            result: SessionPeerAnswer,
            refusals: [MachinePermissionDenied],
        },
        /// Create one session on the destination with its checked local settings.
        SessionPeerStart = mutation "session.peer.start" {
            mutating: true,
            params: start::SessionPeerStartRequest,
            result: start::SessionPeerStartResponse,
            refusals: [MachinePermissionDenied],
        },
        /// Interrupt only a current turn the calling session opened.
        SessionPeerStop = mutation "session.peer.stop" {
            mutating: true,
            params: stop::SessionPeerStopRequest,
            result: SessionPeerReply,
            refusals: [MachinePermissionDenied],
        },
        /// Observe the turn selected on the session's owner.
        SessionPeerWait = query "session.peer.wait" {
            mutating: false,
            params: wait::PeerWaitRequest,
            result: wait::PeerWaitResponse,
            refusals: [MachinePermissionDenied],
        },
        /// Stage a chunk for one exact delivery and its receiving computer.
        SessionPeerFileWrite = mutation "session.peer.file.write" {
            mutating: true,
            params: files::PeerFileWrite,
            result: crate::artifacts::ingest::ArtifactIngestWriteResponse,
            refusals: [MachinePermissionDenied],
        },
        /// Reserve one delivery before putting it on a local provider route.
        SessionPeerSend = mutation "session.peer.send" {
            mutating: true,
            params: send::PeerMessage,
            result: send::PeerReceipt,
            refusals: [MachinePermissionDenied],
        },
        /// Reconcile the original delivery, optionally waiting for its next change.
        SessionPeerReceipt = query "session.peer.receipt" {
            mutating: false,
            params: send::PeerReceiptRequest,
            result: send::PeerReceipt,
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
        Definition::read::<ask::SessionPeerAskRequest>(),
        Definition::read::<discovery::Relevance>(),
        Definition::read::<discovery::SessionSearchArguments>(),
        Definition::read::<discovery::HitPreview>(),
        Definition::read::<discovery::PeerHit>(),
        Definition::read::<discovery::SessionPeerSearchRequest>(),
        Definition::read::<discovery::SessionPeerSearchResponse>(),
        Definition::read::<discovery::SessionPeerOptionsResponse>(),
        Definition::read::<organize::SessionPeerUpdateRequest>(),
        Definition::read::<organize::SessionPeerGroupRequest>(),
        Definition::read::<start::PeerOpening>(),
        Definition::read::<start::StartSettings>(),
        Definition::read::<start::SessionPeerStartRequest>(),
        Definition::read::<start::SessionPeerStartResponse>(),
        Definition::read::<stop::PeerTurn>(),
        Definition::read::<stop::SessionPeerStopRequest>(),
        Definition::read::<wait::PeerWaitTurn>(),
        Definition::read::<wait::PeerWaitRequest>(),
        Definition::read::<wait::PeerWaitResponse>(),
        Definition::read::<files::PeerFile>(),
        Definition::read::<files::PeerFileWrite>(),
        Definition::read::<ReportedSession>(),
        Definition::read::<SessionPeerListRequest>(),
        Definition::read::<SessionPeerListResponse>(),
        Definition::read::<SessionPeerReadRequest>(),
        Definition::read::<SessionPeerReply>(),
        Definition::read::<SessionPeerAnswer>(),
        Definition::read::<send::PeerRoute>(),
        Definition::read::<send::PeerMessage>(),
        Definition::read::<send::PeerReceiptRequest>(),
        Definition::read::<send::PeerReceipt>(),
    ],
    constants: &[],
    method_tables: &[&SESSION_PEER_METHOD_DESCRIPTORS],
};
