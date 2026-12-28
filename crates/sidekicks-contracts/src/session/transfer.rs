//! Moving or copying one session between two authenticated installations.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{IntoStaticStr, VariantArray};

use crate::free_form_string::FilesystemPath;
use crate::internal::branded::branded_uuid_id;
use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::machine::id::MachineId;
use crate::method::methods;
use crate::place::Place;
use crate::project::ProjectId;
use crate::provider::account::record::ProviderAccountId;
use crate::provider::id::ProviderId;
use crate::release_manifest::Sha256Hex;
use crate::repo::git_reads::GitObjectId;
use crate::repo::mount::RepoMountId;
use crate::repo::transfer::{WorkspaceTransferPreview, WorkspaceTransferSelection};
use crate::session::id::SessionId;
use crate::session::methods::SessionTargetRequest;
use crate::trust_statement::DeviceId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;
use crate::wire::text::FreeFormText;

pub mod blocks;

branded_uuid_id! {
    /// One source-minted operation, retained through connection and service restarts.
    SessionTransferId
}

/// A move retains the session identity. A copy always gets a new one.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    VariantArray,
    IntoStaticStr,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum SessionTransferMode {
    /// Give up admission on the original computer before activation.
    Move,
    /// Free the original as soon as its capture is durable.
    Copy,
}

/// The last durable step. A recoverable interruption retains its step.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    VariantArray,
    IntoStaticStr,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum SessionTransferPhase {
    /// Waiting for existing work before acquiring the conversation.
    Waiting,
    /// Freezing the selected records and workspace.
    Preparing,
    /// Delivering the verified inventory.
    Sending,
    /// Checking the staged workspace and native history.
    Checking,
    /// Ownership has passed the point of cancellation.
    Opening,
    /// The destination recorded its activation receipt.
    Complete,
    /// The original retained ownership.
    Canceled,
    /// Reopen the preview to change the selection.
    Failed,
}

/// The source session and the linked computer to ask about.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTransferPreviewRequest {
    /// Original session.
    pub session_id: SessionId,
    /// Intended destination.
    pub machine_id: MachineId,
    /// A returning move can reuse a chat's previous execution environment.
    pub mode: SessionTransferMode,
}

/// A local credential choice, without credentials or home paths.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionTransferAccount {
    /// Registered at the destination.
    pub account_id: ProviderAccountId,
    /// This provider’s current account at the destination.
    pub is_current: bool,
    /// Provider-reported or user-assigned name.
    pub label: FreeFormText<1024>,
}

/// One attached checkout. The receiver looks up its own root again at use.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionTransferProject {
    /// Attached project.
    pub project_id: ProjectId,
    /// Exact mount, including a change of location.
    pub repo_mount_id: RepoMountId,
    /// Project name.
    pub label: FreeFormText<1024>,
    /// Displayed checkout location.
    pub path: FilesystemPath,
    /// Windows or WSL placement where applicable.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Place")]
    pub place: Option<Place>,
    /// Same registered repository as the source.
    pub matches: bool,
    /// Can accept Git history.
    pub git: bool,
    /// A verified current commit, if applicable.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "GitObjectId")]
    pub head: Option<GitObjectId>,
}

/// A read-only preview and the one id the user can confirm.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTransferPreviewResponse {
    /// Retry key for one accepted selection.
    pub transfer_id: SessionTransferId,
    /// Source event position seen at preview.
    pub revision: SafeInt<0>,
    /// Native conversation provider.
    pub provider: ProviderId,
    /// True when the lead uses a fixed account on the source.
    pub source_pinned: bool,
    /// Eligible accounts at the receiving installation.
    pub accounts: BoundedVec<SessionTransferAccount, 0, 1024>,
    /// Attached choices. Managed chats use their own private folder.
    pub projects: BoundedVec<SessionTransferProject, 0, 4096>,
    /// The receiving computer's Windows or WSL placement for a managed chat.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Place")]
    pub chat_place: Option<Place>,
    /// Project files offered for selection.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorkspaceTransferPreview")]
    #[garde(dive)]
    pub workspace: Option<WorkspaceTransferPreview>,
    /// A project whose changes cannot be read can still use an existing checkout.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<1024>")]
    pub files_unavailable: Option<FreeFormText<1024>>,
    /// The action still occupying the original.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<1024>")]
    pub waiting: Option<FreeFormText<1024>>,
}

macro_rules! selection {
    ($(#[$attribute:meta])+ pub struct $name:ident { $($extra:tt)* }) => {
        $(#[$attribute])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        #[garde(allow_unvalidated)]
        pub struct $name {
            /// A single accepted preview.
            pub transfer_id: SessionTransferId,
            /// Source log position.
            pub revision: SafeInt<0>,
            /// The session being captured.
            pub session_id: SessionId,
            /// Destination installation.
            pub machine_id: MachineId,
            /// Destination project, absent for a managed chat.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "ProjectId")]
            pub project_id: Option<ProjectId>,
            /// Destination attachment, absent for a managed chat.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "RepoMountId")]
            pub repo_mount_id: Option<RepoMountId>,
            /// Destination provider account.
            pub account_id: ProviderAccountId,
            /// Follow the destination provider’s current account instead of fixing an account.
            pub follow_current: bool,
            /// Identity and ownership policy.
            pub mode: SessionTransferMode,
            /// Selected project files, absent to use the destination checkout.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "WorkspaceTransferSelection")]
            #[garde(dive)]
            pub files: Option<WorkspaceTransferSelection>,
            $($extra)*
        }
    };
}

selection! {
    /// The choices confirmed by the person.
    pub struct SessionTransferStartRequest {
        /// Allow deferral until the active session work ends.
        pub after_work: bool,
    }
}

selection! {
    /// The frozen capture and destination, including the actual authority checked by each end.
    pub struct SessionTransferPlan {
        /// Computer that accepted the request.
        pub source_machine_id: MachineId,
        /// Device that confirmed the account choice at the source.
        pub device_id: DeviceId,
        /// Verified source checkout and working folder for a project file selection.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Sha256Hex")]
        pub source_checkout: Option<Sha256Hex>,
        /// The source provider. Only this provider can continue its native history.
        pub provider: ProviderId,
        /// The receiving computer's confirmed execution environment for a managed chat.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Place")]
        pub chat_place: Option<Place>,
        /// Git objects already present at the selected destination.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "GitObjectId")]
        pub destination_head: Option<GitObjectId>,
        /// Detect a changed checkout or account even when its display name is unchanged.
        pub destination_digest: Sha256Hex,
    }
}

impl SessionTransferPlan {
    /// Only a move can keep the original session id. Only a project can select files.
    pub fn matches_destination(&self, destination: SessionId) -> bool {
        (self.mode == SessionTransferMode::Move) == (self.session_id == destination)
            && self.project_id.is_some() == self.repo_mount_id.is_some()
            && (self.project_id.is_some() || self.files.is_none())
            && self.source_checkout.is_some() == self.files.is_some()
    }
}

/// A specific operation, even when a later operation involves the same session.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTransferRequest {
    /// Source-minted key.
    pub transfer_id: SessionTransferId,
}

/// Resolve a lost reply by operation, or read the current transfer for a session.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTransferStatusRequest {
    /// The original session.
    pub session_id: SessionId,
    /// When supplied, only this operation may answer.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionTransferId")]
    pub transfer_id: Option<SessionTransferId>,
}

/// Whole progress reading. The receiver counts each verified block once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionTransferProgress {
    /// Durable operation key.
    pub transfer_id: SessionTransferId,
    /// Original conversation.
    pub session_id: SessionId,
    /// Destination computer.
    pub machine_id: MachineId,
    /// Session to open after activation.
    pub destination_session_id: SessionId,
    /// Move or copy.
    pub mode: SessionTransferMode,
    /// Last durable step.
    pub phase: SessionTransferPhase,
    /// Verified bytes, including any intact blocks after a gap.
    pub verified_bytes: SafeInt<0>,
    /// Length of the frozen capture, zero before capture.
    pub total_bytes: SafeInt<0>,
    /// Cancellation is still safe.
    pub can_cancel: bool,
    /// Automatic recovery has stopped.
    pub can_retry: bool,
    /// Work still running or the remedy needed to resume.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<1024>")]
    pub reason: Option<FreeFormText<1024>>,
}

/// Latest operation for a session, including the last settlement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTransferStatus {
    /// Absent before the first accepted operation or after a return move.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionTransferProgress")]
    pub operation: Option<SessionTransferProgress>,
}

/// Ask an authenticated peer which local choices can continue this provider.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTransferDestinationRequest {
    /// The original session, whose previous placement a move must keep.
    pub session_id: SessionId,
    /// Only a move can reuse an existing session.
    pub mode: SessionTransferMode,
    /// Original provider.
    pub provider: ProviderId,
    /// Project sessions need an attached checkout.
    pub project: bool,
    /// A digest of the canonical repository identity, never a remote URL.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Sha256Hex")]
    pub repository: Option<Sha256Hex>,
    /// Recheck only this checkout at confirmation.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RepoMountId")]
    pub selected: Option<RepoMountId>,
}

/// Registered choices, never arbitrary paths accepted from a peer.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTransferDestinationResponse {
    /// Local accounts on this provider.
    pub accounts: BoundedVec<SessionTransferAccount, 0, 1024>,
    /// Attached projects on this computer.
    pub projects: BoundedVec<SessionTransferProject, 0, 4096>,
    /// Windows or WSL placement for a managed chat on this computer.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Place")]
    pub chat_place: Option<Place>,
}

/// Record an inert incoming capture under its original machine grant.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTransferPrepareRequest {
    /// Exact selection.
    #[garde(dive)]
    pub plan: SessionTransferPlan,
    /// Session to publish. Equal to the original only for Move.
    pub destination_session_id: SessionId,
    /// Successive ownership revision, independent of the event position.
    pub ownership_revision: SafeInt<1>,
    /// This page commits the inventory length, final positions and preceding digest chain.
    #[garde(dive)]
    pub final_page: blocks::SessionTransferInventoryRequest,
    /// Required staging bytes.
    pub total_bytes: SafeInt<0>,
}

/// Durable destination receipt. Missing cannot be interpreted as canceled after cutover.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTransferReceiptResponse {
    /// The step actually reached by this operation at the receiver.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionTransferPhase")]
    pub phase: Option<SessionTransferPhase>,
}

methods! {
    /// Controls for the original conversation.
    pub const SESSION_TRANSFER_METHOD_DESCRIPTORS = [
        /// Resolve the real destination before accepting a transfer.
        SessionTransferPreview = query "session.transfer.preview" {
            mutating: false, params: SessionTransferPreviewRequest,
            result: SessionTransferPreviewResponse,
            refusals: [SessionChangeRefused, MachinePermissionDenied, MachineRemoteControlOff],
        },
        /// Accept one confirmed preview.
        SessionTransferStart = mutation "session.transfer.start" {
            mutating: true, params: SessionTransferStartRequest, result: SessionTransferStatus,
            refusals: [SessionChangeRefused, MachinePermissionDenied, MachineRemoteControlOff],
        },
        /// Read a durable step without opening a subscription.
        SessionTransferStatusRead = query "session.transfer.status" {
            mutating: false, params: SessionTransferStatusRequest, result: SessionTransferStatus,
            refusals: [],
        },
        /// Follow one session's most recent operation.
        SessionTransferSubscribe = subscription "session.transfer.subscribe" {
            mutating: false, params: SessionTargetRequest, result: SubscribeAcknowledgmentResponse,
            emission: SessionTransferStatus, refusals: [],
        },
        /// Cancel an operation before authority changes hands.
        SessionTransferCancel = mutation "session.transfer.cancel" {
            mutating: true, params: SessionTransferRequest, result: SessionTransferStatus,
            refusals: [SessionChangeRefused, MachinePermissionDenied],
        },
        /// Retry the same operation after its own recovery stopped.
        SessionTransferRetry = mutation "session.transfer.retry" {
            mutating: true, params: SessionTransferRequest, result: SessionTransferStatus,
            refusals: [SessionChangeRefused, MachinePermissionDenied],
        },
    ];
}

methods! {
    /// Machine endpoints are unavailable through the desktop proxy.
    pub const SESSION_TRANSFER_PEER_METHOD_DESCRIPTORS = [
        /// Return attached choices to an authenticated machine.
        SessionTransferDestination = query "session.transfer.destination" {
            mutating: false, params: SessionTransferDestinationRequest,
            result: SessionTransferDestinationResponse,
            refusals: [MachinePermissionDenied, SessionChangeRefused],
        },
        /// Reserve private staging.
        SessionTransferPrepare = mutation "session.transfer.prepare" {
            mutating: true, params: SessionTransferPrepareRequest,
            result: SessionTransferReceiptResponse,
            refusals: [MachinePermissionDenied, SessionChangeRefused],
        },
        /// Verify installed bytes and prepare an inert conversation.
        SessionTransferVerify = mutation "session.transfer.verify" {
            mutating: true, params: SessionTransferRequest, result: SessionTransferReceiptResponse,
            refusals: [MachinePermissionDenied, SessionChangeRefused],
        },
        /// Publish the single prepared conversation.
        SessionTransferActivate = mutation "session.transfer.activate" {
            mutating: true, params: SessionTransferRequest, result: SessionTransferReceiptResponse,
            refusals: [MachinePermissionDenied, SessionChangeRefused],
        },
        /// Resolve a lost reply.
        SessionTransferReceipt = query "session.transfer.receipt" {
            mutating: false, params: SessionTransferRequest, result: SessionTransferReceiptResponse,
            refusals: [MachinePermissionDenied],
        },
        /// Withdraw a reservation before activation.
        SessionTransferDiscard = mutation "session.transfer.discard" {
            mutating: true, params: SessionTransferRequest, result: SessionTransferReceiptResponse,
            refusals: [MachinePermissionDenied, SessionChangeRefused],
        },
    ];
}

/// The session transfer contracts consumed by the console and the peer services.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "session/transfer",
    doc: "Move or copy one session between linked computers.",
    definitions: &[
        Definition::read::<SessionTransferId>(),
        Definition::read::<SessionTransferMode>(),
        Definition::read::<SessionTransferPhase>(),
        Definition::read::<SessionTransferPreviewRequest>(),
        Definition::read::<SessionTransferAccount>(),
        Definition::read::<SessionTransferProject>(),
        Definition::read::<SessionTransferPreviewResponse>(),
        Definition::read::<SessionTransferStartRequest>(),
        Definition::read::<SessionTransferPlan>(),
        Definition::read::<SessionTransferRequest>(),
        Definition::read::<SessionTransferStatusRequest>(),
        Definition::read::<SessionTransferProgress>(),
        Definition::read::<SessionTransferStatus>(),
        Definition::read::<SessionTransferDestinationRequest>(),
        Definition::read::<SessionTransferDestinationResponse>(),
        Definition::read::<SessionTransferPrepareRequest>(),
        Definition::read::<SessionTransferReceiptResponse>(),
    ],
    constants: &[],
    method_tables: &[
        &SESSION_TRANSFER_METHOD_DESCRIPTORS,
        &SESSION_TRANSFER_PEER_METHOD_DESCRIPTORS,
    ],
};
