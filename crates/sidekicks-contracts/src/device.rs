//! The device requests: list, link, rename, revoke, forget, push address, notification switches,
//! and the desktop's control-plane calls through the background service. The keys and statement
//! chain they carry belong to `trust_statement`.
//!
//! Two boundaries meet here, each with its own table. The control plane serves `device.subscribe`,
//! linking, rename, revoke, forget, `device.statement.list` and `device.pushAddress.update`; a
//! machine's service serves `device.statement.apply`, `device.trusted.list`,
//! `device.notificationSettings.update`, `controlPlane.call` and `controlPlane.subscribe`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::VariantArray;

use crate::account::methods::AccountReadResponse;
use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::machine::id::MachineId;
use crate::machine::settings::NotificationKindSwitches;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::trust_statement::{
    ChannelPublicKey, DeviceId, DeviceRenamedStatement, DeviceRevokedStatement, IdentityPublicKey,
    PasskeyId, PlatformDescription, TrustName, TrustSigner, TrustStatement, TrustStatementHash,
    TrustStatementKind,
};
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::web_address::HttpsAddress;
use crate::webauthn::ceremony::UserHandle;
use crate::wire::base64::{Base64Array, Base64UrlText};
use crate::wire::instant::WireInstant;
use crate::wire::list::BoundedVec;
use crate::wire::text::FreeFormText;
use crate::wire::{AnyValue, NullableSchema, named_scalar, nullable};

pub mod history;
pub mod link;
mod selection;
pub use link::{
    DeviceLinkCancelRequest, DeviceLinkClaimRequest, DeviceLinkClaimResponse,
    DeviceLinkConfirmRequest, DeviceLinkPending, DeviceLinkReadRequest, DeviceLinkRedeemRequest,
    DeviceLinkRedeemResponse, DeviceLinkStartResponse, LinkHost, LinkPredecessor, LinkRecipient,
    LinkStatement, TrustedMachineKey,
};
pub use selection::{
    ConfirmLink, DisableMachine, LinkAddress, LinkComparison, LinkDigits, RemoveMachine,
    RenameDevice, RenameMachine, RevokeDevice, StartedLink,
};

ts_constants! {
    /// The longest app or service version string.
    pub const APP_VERSION_MAX_LEN: usize = 64;
    /// The longest pairing id the control plane mints for one link.
    pub const PAIRING_ID_MAX_LEN: usize = 256;
    /// A link and its proof expire together five minutes after start.
    pub const LINK_LIFETIME_SECONDS: u64 = 300;
    /// Recovery when the pairing has expired.
    pub const DEVICE_LINK_EXPIRED: &str =
        "This link has expired. Make a new one on a device you have already linked.";
    /// Recovery when the pairing ended without an enrollment.
    pub const DEVICE_LINK_UNFINISHED: &str = "Nothing was linked. Make a new link to try again.";
    /// The longest push address: an APNs token or a Web Push endpoint.
    pub const PUSH_ADDRESS_MAX_LEN: usize = 2048;
    /// Where a device's pushes go.
    PUSH_PLATFORMS = PushPlatform::VARIANTS;
    /// The forwarded procedures, in one closed list.
    CONTROL_PLANE_CALL_PROCEDURES = ControlPlaneCallProcedure::VARIANTS;
}

/// An app or service version.
pub type AppVersion = FreeFormText<APP_VERSION_MAX_LEN>;

/// A single-use pairing's id.
pub type PairingId = FreeFormText<PAIRING_ID_MAX_LEN>;

// device.subscribe: the machines, devices and passkeys, live

/// A machine card's facts. `This machine` is the reader's own comparison of `machineId`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct MachineEntry {
    /// The machine.
    pub machine_id: MachineId,
    /// Its name.
    pub name: TrustName,
    /// Its platform.
    pub platform: PlatformDescription,
    /// Its service's version.
    pub service_version: AppVersion,
    /// Whether the account allows Remote Control, independent of current reachability.
    pub remote_control: bool,
    /// Whether the machine holds its relay connection now.
    pub reachable: bool,
    /// The end of its last relay connection; `null` while it has never connected.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<WireInstant>")]
    #[garde(dive)]
    pub last_seen_at: Option<WireInstant>,
}

/// A device card's facts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DeviceEntry {
    /// The device.
    pub device_id: DeviceId,
    /// Its name.
    pub name: TrustName,
    /// Its platform.
    pub platform: PlatformDescription,
    /// The app version once reported by the device.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<AppVersion>")]
    pub app_version: Option<AppVersion>,
    /// Whether the device holds a relay connection now.
    pub connected: bool,
    /// The end of its last relay connection; `null` while it has never connected.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<WireInstant>")]
    #[garde(dive)]
    pub last_seen_at: Option<WireInstant>,
    /// When it was linked.
    #[garde(dive)]
    pub linked_at: WireInstant,
    /// Whose key linked it.
    pub linked_by: TrustSigner,
    /// The linking device's signed name at revocation, even after its card was forgotten.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<TrustName>")]
    pub revoked_linker: Option<TrustName>,
    /// When it was revoked; `null` while it is trusted. A revoked card sits in `Revoked`.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<WireInstant>")]
    #[garde(dive)]
    pub revoked_at: Option<WireInstant>,
    /// The machines that have not yet fetched its revoke; each drops it when it next connects.
    pub revoke_pending_on_machine_ids: Vec<MachineId>,
    /// Its key kept displacing its own connection, so it is in two places at once.
    pub seen_in_two_places: bool,
}

/// A passkey row's facts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PasskeyEntry {
    /// The passkey.
    pub passkey_id: PasskeyId,
    /// The platform that holds it.
    pub platform: PlatformDescription,
    /// When it was added.
    #[garde(dive)]
    pub added_at: WireInstant,
    /// Whose key added it, so a passkey a since-revoked device added is flagged.
    pub added_by: TrustSigner,
}

/// The list now, which the live read answers with before its first change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceListSnapshot {
    /// The active account and current label for its passkeys.
    #[garde(dive)]
    pub account: AccountReadResponse,
    /// The signed-in user’s WebAuthn handle, for the authenticator’s credential list.
    #[garde(skip)]
    pub user_handle: UserHandle,
    /// The latest statement reflected in these rows, `null` only before the chain opens.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<TrustStatementHash>")]
    #[garde(skip)]
    pub statement_head: Option<TrustStatementHash>,
    /// The machines.
    #[garde(dive)]
    pub machines: Vec<MachineEntry>,
    /// The devices.
    #[garde(dive)]
    pub devices: Vec<DeviceEntry>,
    /// The passkeys.
    #[garde(dive)]
    pub passkeys: Vec<PasskeyEntry>,
}

/// A new statement on the live read, named by its statement's kind, so a reader never meets an
/// event whose name and statement disagree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceStatementEvent {
    /// The statement's kind.
    #[serde(rename = "type")]
    #[garde(custom(|kind: &TrustStatementKind, (): &()| {
        if *kind == self.statement.kind() {
            Ok(())
        } else {
            Err(garde::Error::new("a statement event is named by its statement's kind"))
        }
    }))]
    #[schemars(extend("const" = { "$data": "1/statement/kind" }))]
    pub kind: TrustStatementKind,
    /// The statement.
    #[garde(dive)]
    pub statement: TrustStatement,
}

/// A change on the live read that is not a statement: a revoked device's row forgotten, or a
/// machine's registration refreshed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(tag = "type", rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum DeviceListRowEvent {
    /// A revoked device's row was forgotten; its `device.revoked` stays in the chain.
    #[serde(rename = "device.forgotten")]
    DeviceForgotten {
        /// The device.
        #[garde(skip)]
        device_id: DeviceId,
    },
    /// A machine's registration was refreshed.
    #[serde(rename = "machine.registered")]
    MachineRegistered {
        /// The machine.
        #[garde(dive)]
        machine: MachineEntry,
    },
}

/// A statement or row event describes a change. A complete snapshot replaces the list
/// after changes, including permission changes without a new statement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
pub enum DeviceListEvent {
    /// A new statement.
    Statement(#[garde(dive)] DeviceStatementEvent),
    /// A row's change.
    Row(#[garde(dive)] DeviceListRowEvent),
    /// The current list and the chain head it reflects.
    Snapshot(#[garde(dive)] DeviceListSnapshot),
}

// Rename, revoke, forget

/// A rename, as the `device.renamed` statement the renaming device signs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceRenameRequest {
    /// The statement.
    #[garde(dive)]
    pub statement: DeviceRenamedStatement,
}

/// A revoke, as the `device.revoked` statement the revoking device signs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceRevokeRequest {
    /// The statement.
    #[garde(dive)]
    pub statement: DeviceRevokedStatement,
}

/// Removes a revoked device's row; its `device.revoked` stays in the chain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DeviceForgetRequest {
    /// Guard the displayed revoked enrollment even if the id has since been used again.
    pub statement_head: TrustStatementHash,
    /// The device.
    pub device_id: DeviceId,
}

// The chain, fetched and handed on

/// The chain after a given statement; `null` asks for it from the start.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DeviceStatementListRequest {
    /// The statement to start after.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<TrustStatementHash>")]
    pub after: Option<TrustStatementHash>,
}

/// Statements in chain order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceStatementListResponse {
    /// The statements.
    #[garde(dive)]
    pub statements: Vec<TrustStatement>,
}

/// Statements a device has seen, handed to a machine, which verifies each against the chain it
/// holds before it keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceStatementApplyRequest {
    /// The statements, at least one.
    #[garde(dive)]
    pub statements: BoundedVec<TrustStatement, 1, { usize::MAX }>,
}

/// One device as this machine's verified chain sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TrustedDevice {
    /// The device.
    pub device_id: DeviceId,
    /// Its name.
    pub name: TrustName,
    /// Its platform.
    pub platform: PlatformDescription,
    /// Its identity key.
    pub identity_key: IdentityPublicKey,
    /// Its channel key.
    pub channel_key: ChannelPublicKey,
    /// The statement that trusts it.
    pub trusted_by: TrustStatementHash,
    /// When its key ended; `null` while it is trusted.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<WireInstant>")]
    #[garde(dive)]
    pub revoked_at: Option<WireInstant>,
}

/// A machine's own verified view of the trusted devices.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceTrustedListResponse {
    /// Latest statement verified by the machine in the same read as these devices.
    #[garde(skip)]
    pub statement_head: TrustStatementHash,
    /// The devices.
    #[garde(dive)]
    pub devices: Vec<TrustedDevice>,
}

// Push address and notification switches

/// Where a device's pushes go.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, VariantArray,
)]
#[serde(rename_all = "camelCase")]
pub enum PushPlatform {
    /// Apple's push service.
    Apns,
    /// A browser's Web Push endpoint.
    WebPush,
}

/// The calling device's push address: its APNs token or its Web Push endpoint. Set
/// at link time and whenever the platform changes it. The control plane posts to a Web Push
/// endpoint, so that one is an `https:` address, never somewhere no push service lives.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "platform",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum DevicePushAddressUpdateRequest {
    /// An APNs token.
    Apns {
        /// The token.
        address: FreeFormText<PUSH_ADDRESS_MAX_LEN>,
    },
    /// A Web Push endpoint.
    WebPush {
        /// The endpoint.
        address: HttpsAddress<PUSH_ADDRESS_MAX_LEN>,
    },
}

/// A Web Push subscription's own keys (RFC 8291), base64url as the browser hands them over.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebPushKeys {
    /// The subscription's 65-byte P-256 public key, 87 base64url characters.
    pub p256dh: Base64UrlText<87, 87>,
    /// The subscription's 16-byte authentication secret, 22 base64url characters.
    pub auth: Base64UrlText<22, 22>,
}

/// A device's own switches and push keys, handed to a machine on every connection and whenever one
/// changes. The machine keeps the copy only to decide before it sends, and never edits it.
/// `pushKey` is the 1,216-byte X-Wing public key a push is sealed to, standard base64.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DeviceNotificationSettingsUpdateRequest {
    /// `Notify me outside the app`.
    pub notify_outside_the_app: bool,
    /// `Show a count on the app icon`.
    pub count_on_app_icon: bool,
    /// The kinds a notification is shown for.
    pub kinds: NotificationKindSwitches,
    /// The X-Wing public key a push is sealed to.
    pub push_key: Base64Array<1216>,
    /// A browser's Web Push keys.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WebPushKeys")]
    pub web_push_keys: Option<WebPushKeys>,
}

methods! {
    /// The device procedures the control plane serves.
    pub const DEVICE_CONTROL_PLANE_METHOD_DESCRIPTORS = [
        /// The machines, devices and passkeys, live.
        DeviceSubscribe = subscription "device.subscribe" {
            mutating: false,
            params: EmptyPayload,
            result: DeviceListSnapshot,
            emission: DeviceListEvent,
            refusals: [],
        },
        /// Opens a single-use pairing.
        DeviceLinkStart = mutation "device.link.start" {
            mutating: true,
            params: EmptyPayload,
            result: DeviceLinkStartResponse,
            refusals: [DeviceStatementRefused],
        },
        /// The new device's half of the link.
        DeviceLinkRedeem = mutation "device.link.redeem" {
            mutating: true,
            params: DeviceLinkRedeemRequest,
            result: DeviceLinkRedeemResponse,
            refusals: [DeviceLinkExpired, DeviceStatementRefused, MachineKeyChanged],
        },
        /// Wait for this pairing's proposal without consuming it.
        DeviceLinkRead = query "device.link.read" {
            mutating: false,
            params: DeviceLinkReadRequest,
            result: DeviceLinkPending,
            refusals: [DeviceLinkExpired, DeviceStatementRefused],
        },
        /// Claim the linked grant with the same proof key used to redeem the link.
        DeviceLinkClaim = mutation "device.link.claim" {
            mutating: true,
            params: DeviceLinkClaimRequest,
            result: DeviceLinkClaimResponse,
            refusals: [DeviceLinkExpired, DeviceStatementRefused],
        },
        /// `It matches`.
        DeviceLinkConfirm = mutation "device.link.confirm" {
            mutating: true,
            params: DeviceLinkConfirmRequest,
            result: EmptyPayload,
            refusals: [DeviceLinkExpired, DeviceStatementRefused],
        },
        /// Ends a pairing with nothing linked.
        DeviceLinkCancel = mutation "device.link.cancel" {
            mutating: true,
            params: DeviceLinkCancelRequest,
            result: EmptyPayload,
            refusals: [DeviceLinkExpired, DeviceStatementRefused],
        },
        /// Renames a device.
        DeviceRename = mutation "device.rename" {
            mutating: true,
            params: DeviceRenameRequest,
            result: EmptyPayload,
            refusals: [DeviceStatementRefused],
        },
        /// Revokes a device.
        DeviceRevoke = mutation "device.revoke" {
            mutating: true,
            params: DeviceRevokeRequest,
            result: EmptyPayload,
            refusals: [DeviceStatementRefused],
        },
        /// Forgets a revoked device's row.
        DeviceForget = mutation "device.forget" {
            mutating: true,
            params: DeviceForgetRequest,
            result: EmptyPayload,
            refusals: [DeviceStatementRefused],
        },
        /// The chain after a statement.
        DeviceStatementList = query "device.statement.list" {
            mutating: false,
            params: DeviceStatementListRequest,
            result: DeviceStatementListResponse,
            refusals: [DeviceStatementNotFound],
        },
        /// Sets the calling device's push address.
        DevicePushAddressUpdate = mutation "device.pushAddress.update" {
            mutating: true,
            params: DevicePushAddressUpdateRequest,
            result: EmptyPayload,
            refusals: [DevicePushRefused],
        },
    ];
}

methods! {
    /// The device methods a machine's service answers over the channel.
    pub const DEVICE_METHOD_DESCRIPTORS = [
        /// Statements a device has seen, verified before they are kept.
        DeviceStatementApply = mutation "device.statement.apply" {
            mutating: true,
            params: DeviceStatementApplyRequest,
            result: EmptyPayload,
            refusals: [AccountNotSignedIn, AuthCallerRefused, DeviceStatementRefused],
        },
        /// This machine's verified view of the trusted devices.
        DeviceTrustedList = query "device.trusted.list" {
            mutating: false,
            params: EmptyPayload,
            result: DeviceTrustedListResponse,
            refusals: [AccountNotSignedIn, AuthCallerRefused, DeviceStatementRefused],
        },
        /// A device's own switches and push keys.
        DeviceNotificationSettingsUpdate = mutation "device.notificationSettings.update" {
            mutating: true,
            params: DeviceNotificationSettingsUpdateRequest,
            result: EmptyPayload,
            refusals: [AccountNotSignedIn, AuthCallerRefused, DeviceStatementRefused],
        },
    ];
}

// controlPlane.call: the desktop's control-plane calls, through the service

// Keep the published procedure list and each nested request's schema together.
// No other method (in particular relay negotiation) can enter through this path.
macro_rules! forwarded_calls {
    ($($method:ident($input:ty) = $name:literal,)+) => {
        /// The control-plane procedures the service can sign for this window.
        #[derive(
            Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize,
            JsonSchema, VariantArray,
        )]
        pub enum ControlPlaneCallProcedure {$(
            #[doc = $name]
            #[serde(rename = $name)]
            $method,
        )+}

        /// A local request. Validate the selected procedure's own input before signing.
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
        #[serde(tag = "procedure", deny_unknown_fields)]
        pub enum ControlPlaneCallRequest {$(
            #[doc = $name]
            #[serde(rename = $name)]
            $method {
                /// The local selection or hosted request, as appropriate.
                #[garde(dive)]
                input: $input,
            },
        )+}
    };
}

forwarded_calls! {
    DeviceLinkStart(EmptyPayload) = "device.link.start",
    DeviceLinkRead(DeviceLinkReadRequest) = "device.link.read",
    DeviceLinkConfirm(ConfirmLink) = "device.link.confirm",
    DeviceLinkCancel(DeviceLinkCancelRequest) = "device.link.cancel",
    DeviceRename(RenameDevice) = "device.rename",
    DeviceRevoke(RevokeDevice) = "device.revoke",
    DeviceForget(DeviceForgetRequest) = "device.forget",
    DeviceStatementList(DeviceStatementListRequest) = "device.statement.list",
    DevicePushAddressUpdate(DevicePushAddressUpdateRequest) = "device.pushAddress.update",
    MachineRename(RenameMachine) = "machine.rename",
    MachineRemove(RemoveMachine) = "machine.remove",
    MachineRemoteControlUpdate(DisableMachine) = "machine.remoteControl.update",
}

named_scalar! {
    /// The forwarded procedure's own result.
    ControlPlaneCallResponse(AnyValue) unordered
}

/// The local caller can follow only the account's device list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(tag = "procedure", deny_unknown_fields)]
pub enum ControlPlaneSubscribeRequest {
    /// Share this computer's existing authenticated device stream.
    #[serde(rename = "device.subscribe")]
    DeviceSubscribe {
        /// The control plane takes no user or machine selection.
        #[garde(dive)]
        input: EmptyPayload,
    },
}

/// Why the last confirmed list cannot yet be refreshed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum DeviceListHeldReason {
    /// A new read is in progress.
    Connecting,
    /// The last read failed.
    Unreachable,
    /// A single requested read has ended. No connection follows the list.
    NotFollowing,
}

/// Why there is no list to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum DeviceListUnreadReason {
    /// No read has succeeded.
    Unreachable,
    /// No account remains signed in.
    SignedOut,
}

/// A verified passkey replacement of an active key since this computer joined.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MachineKeyReplacement {
    /// The other computer that changed keys.
    pub machine_id: MachineId,
    /// Hash of the replacement statement. A rename leaves this unchanged.
    pub statement: TrustStatementHash,
}

/// One complete reading, replacing any earlier list and its connection state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum DeviceListReading {
    /// The current list.
    Live {
        /// Each update carries the whole list.
        #[garde(dive)]
        list: DeviceListSnapshot,
        /// Key replacements at this verified head.
        #[garde(skip)]
        key_replacements: Vec<MachineKeyReplacement>,
        /// This computer's own connection is held until the person chooses to reconnect.
        #[garde(skip)]
        displaced: bool,
    },
    /// The last successful read while reconnecting.
    Held {
        /// Reachability and connection indicators in this list are historical.
        #[garde(dive)]
        list: DeviceListSnapshot,
        /// Key replacements at this verified head.
        #[garde(skip)]
        key_replacements: Vec<MachineKeyReplacement>,
        /// This computer's own connection is held until the person chooses to reconnect.
        #[garde(skip)]
        displaced: bool,
        /// When this list was read.
        #[garde(dive)]
        as_of: WireInstant,
        /// Why this list is no longer live.
        #[garde(skip)]
        reason: DeviceListHeldReason,
    },
    /// No list is available.
    Unread {
        /// Why no list can be shown.
        #[garde(skip)]
        reason: DeviceListUnreadReason,
        /// Local connection holds remain visible when the issuer cannot supply a list.
        #[garde(skip)]
        displaced: bool,
    },
}

methods! {
    /// The methods the service answers for the window's control-plane calls.
    pub const CONTROL_PLANE_METHOD_DESCRIPTORS = [
        /// Share one authenticated live read between all local callers.
        ControlPlaneSubscribe = subscription "controlPlane.subscribe" {
            mutating: false,
            params: ControlPlaneSubscribeRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: DeviceListReading,
            refusals: [AuthCallerRefused],
        },
        /// Forwards one call to the control plane.
        ControlPlaneCall = mutation "controlPlane.call" {
            mutating: true,
            params: ControlPlaneCallRequest,
            result: ControlPlaneCallResponse,
            refusals: [
                AccountNotSignedIn,
                AuthCallerRefused,
                DeviceLinkExpired,
                DevicePushRefused,
                DeviceStatementNotFound,
                DeviceStatementRefused,
                MachinePermissionDenied,
                MachineRemoteControlOnlyAtThisComputer,
                RelayConnectionFailed,
                RelayRateLimited,
            ],
        },
    ];
}

/// The TypeScript module of the device requests.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "device",
    doc: "The device requests: list, link, rename, revoke, forget, push address, notification \
          switches, and the desktop's control-plane calls through the background service.",
    definitions: &[
        Definition::read::<MachineEntry>(),
        Definition::read::<DeviceEntry>(),
        Definition::read::<PasskeyEntry>(),
        Definition::read::<DeviceListSnapshot>().checked(),
        Definition::read::<DeviceStatementEvent>(),
        Definition::read::<DeviceListRowEvent>(),
        Definition::read::<DeviceListEvent>().checked(),
        Definition::read::<LinkHost>(),
        Definition::read::<LinkStatement>(),
        Definition::read::<DeviceLinkReadRequest>(),
        Definition::read::<DeviceLinkPending>().checked(),
        Definition::read::<DeviceLinkClaimRequest>(),
        Definition::read::<DeviceLinkClaimResponse>().checked(),
        Definition::read::<LinkAddress>(),
        Definition::read::<LinkDigits>(),
        Definition::read::<LinkComparison>(),
        Definition::read::<ConfirmLink>(),
        Definition::read::<StartedLink>(),
        Definition::read::<DisableMachine>(),
        Definition::read::<RemoveMachine>(),
        Definition::read::<RenameDevice>(),
        Definition::read::<RenameMachine>(),
        Definition::read::<RevokeDevice>(),
        Definition::read::<DeviceLinkStartResponse>().checked(),
        Definition::read::<LinkPredecessor>(),
        Definition::read::<TrustedMachineKey>(),
        Definition::read::<DeviceLinkRedeemResponse>().checked(),
        Definition::read::<DeviceLinkConfirmRequest>(),
        Definition::read::<DeviceLinkCancelRequest>(),
        Definition::read::<DeviceRenameRequest>(),
        Definition::read::<DeviceRevokeRequest>(),
        Definition::read::<DeviceForgetRequest>(),
        Definition::read::<DeviceStatementListRequest>(),
        Definition::read::<DeviceStatementListResponse>().checked(),
        Definition::read::<DeviceStatementApplyRequest>(),
        Definition::read::<TrustedDevice>(),
        Definition::read::<DeviceTrustedListResponse>().checked(),
        Definition::read::<ControlPlaneSubscribeRequest>(),
        Definition::read::<DeviceListHeldReason>(),
        Definition::read::<DeviceListUnreadReason>(),
        Definition::read::<MachineKeyReplacement>(),
        Definition::read::<DeviceListReading>(),
        Definition::read::<ControlPlaneCallResponse>(),
        Definition::read::<PushPlatform>(),
        Definition::read::<WebPushKeys>(),
        Definition::read::<ControlPlaneCallProcedure>(),
        Definition::read::<ControlPlaneCallRequest>(),
        Definition::read::<DeviceLinkRedeemRequest>(),
        Definition::read::<DeviceNotificationSettingsUpdateRequest>(),
        Definition::read::<DevicePushAddressUpdateRequest>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[
        &DEVICE_CONTROL_PLANE_METHOD_DESCRIPTORS,
        &DEVICE_METHOD_DESCRIPTORS,
        &CONTROL_PLANE_METHOD_DESCRIPTORS,
    ],
};
