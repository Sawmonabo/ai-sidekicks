// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The device requests: list, link, rename, revoke, forget, push address, notification switches, and the desktop's control-plane calls through the background service.

import type { AccountReadResponse } from "./account/methods.js";
import type { PeerId } from "./channel.js";
import type { WireInstant } from "./internal/wire-scalars.js";
import type { SubscribeAcknowledgmentResponse } from "./jsonrpc/streaming.js";
import type { MachineId } from "./machine/id.js";
import type { NotificationKindSwitches } from "./machine/settings.js";
import type { EmptyPayload } from "./method-descriptor.js";
import type {
  ChannelPublicKey,
  DeviceId,
  DeviceLinkedStatement,
  DeviceRenamedStatement,
  DeviceRevokedStatement,
  IdentityPublicKey,
  MachineAddedStatement,
  MachineIdentityKey,
  TrustSigner,
  TrustStatement,
  TrustStatementHash,
  TrustStatementKind,
} from "./trust-statement.js";
import type { WebAuthnAuthenticationVerifyResponse } from "./webauthn/ceremony.js";

/** The longest app or service version string. */
export const APP_VERSION_MAX_LEN = 64 as const;

/** The longest pairing id the control plane mints for one link. */
export const PAIRING_ID_MAX_LEN = 256 as const;

/** A link and its proof expire together five minutes after start. */
export const LINK_LIFETIME_SECONDS = 300 as const;

/** Recovery when the pairing has expired. */
export const DEVICE_LINK_EXPIRED =
  "This link has expired. Make a new one on a device you have already linked." as const;

/** Recovery when the pairing ended without an enrollment. */
export const DEVICE_LINK_UNFINISHED = "Nothing was linked. Make a new link to try again." as const;

/** The longest push address: an APNs token or a Web Push endpoint. */
export const PUSH_ADDRESS_MAX_LEN = 2048 as const;

/** Where a device's pushes go. */
export const PUSH_PLATFORMS = ["apns", "webPush"] as const;

/** The forwarded procedures, in one closed list. */
export const CONTROL_PLANE_CALL_PROCEDURES = [
  "device.link.start",
  "device.link.read",
  "device.link.confirm",
  "device.link.cancel",
  "device.rename",
  "device.revoke",
  "device.forget",
  "device.statement.list",
  "device.pushAddress.update",
  "machine.rename",
  "machine.remove",
  "machine.remoteControl.update",
] as const;

/**
 * A change on the live read that is not a statement: a revoked device's row forgotten, or a
 * machine's registration refreshed.
 */
export type DeviceListRowEvent =
  | {
      type: "device.forgotten";
      /**
       * The device.
       */
      deviceId: DeviceId;
    }
  | {
      type: "machine.registered";
      /**
       * The machine.
       */
      machine: MachineEntry;
    };
/**
 * A statement or row event describes a change. A complete snapshot replaces the list
 * after changes, including permission changes without a new statement.
 */
export type DeviceListEvent = DeviceStatementEvent | DeviceListRowEvent | DeviceListSnapshot;
/**
 * The enrolling application. Its label confers no privileges.
 */
export type LinkHost = "web" | "iPhone" | "desktop";
/**
 * Exactly one of the two enrollments that a link can authorize.
 */
export type LinkStatement = DeviceLinkedStatement | MachineAddedStatement;
/**
 * What the original sign-in needs to check the proof and sign at this exact head.
 */
export type DeviceLinkPending =
  | {
      state: "waiting";
    }
  | {
      state: "redeemed";
      /**
       * What the new installation sent.
       */
      proposal: DeviceLinkRedeemRequest;
      /**
       * The thumbprint of the key that proved possession.
       */
      proofKeyThumbprint: string;
      /**
       * The active machine keys in comparison order.
       */
      machineKeys: TrustedMachineKey[];
      /**
       * The predecessor the original sign-in must verify before signing.
       */
      statementHead: TrustStatementHash;
    };
/**
 * The outcome for the new installation.
 */
export type DeviceLinkClaimResponse =
  | {
      state: "waiting";
    }
  | {
      state: "linked";
      /**
       * The signed enrollment committed by the original sign-in.
       */
      statement: LinkStatement;
      /**
       * The account and its proof-bound sign-in.
       */
      grant: WebAuthnAuthenticationVerifyResponse;
    };
/**
 * An HTTPS link carrying a one-time secret in the fragment only.
 */
export type LinkAddress = string;
/**
 * The six ASCII digits shown on both devices, before grouping for display.
 */
export type LinkDigits = string;
/**
 * The initiating machine alone verifies the proposal and calculates the comparison.
 */
export type LinkComparison =
  | {
      type: "waiting";
    }
  | {
      type: "ready";
      /**
       * Name supplied by the new client.
       */
      name: string;
      /**
       * Platform supplied by the new client.
       */
      platform: string;
      /**
       * The comparison on this computer.
       */
      digits: LinkDigits;
    };
/**
 * The recipient's evidence of an earlier enrollment of this computer.
 */
export type LinkPredecessor =
  | {
      kind: "retained";
      /**
       * The hash in this computer's verified history.
       */
      addition: TrustStatementHash;
    }
  | {
      kind: "unclaimed";
      /**
       * The original installed signing key.
       */
      identityKey: MachineIdentityKey;
      /**
       * The original installed channel key.
       */
      channelKey: ChannelPublicKey;
    };
/**
 * The local caller can follow only the account's device list.
 */
export type ControlPlaneSubscribeRequest = {
  procedure: "device.subscribe";
  /**
   * The control plane takes no user or machine selection.
   */
  input: EmptyPayload;
};
/**
 * Why the last confirmed list cannot yet be refreshed.
 */
export type DeviceListHeldReason = "connecting" | "unreachable" | "notFollowing";
/**
 * Why there is no list to show.
 */
export type DeviceListUnreadReason = "unreachable" | "signedOut";
/**
 * One complete reading, replacing any earlier list and its connection state.
 */
export type DeviceListReading =
  | {
      type: "live";
      /**
       * Each update carries the whole list.
       */
      list: DeviceListSnapshot;
      /**
       * Key replacements at this verified head.
       */
      keyReplacements: MachineKeyReplacement[];
      /**
       * This computer's own connection is held until the person chooses to reconnect.
       */
      displaced: boolean;
    }
  | {
      type: "held";
      /**
       * Reachability and connection indicators in this list are historical.
       */
      list: DeviceListSnapshot;
      /**
       * Key replacements at this verified head.
       */
      keyReplacements: MachineKeyReplacement[];
      /**
       * This computer's own connection is held until the person chooses to reconnect.
       */
      displaced: boolean;
      /**
       * When this list was read.
       */
      asOf: WireInstant;
      /**
       * Why this list is no longer live.
       */
      reason: DeviceListHeldReason;
    }
  | {
      type: "unread";
      /**
       * Why no list can be shown.
       */
      reason: DeviceListUnreadReason;
      /**
       * Local connection holds remain visible when the issuer cannot supply a list.
       */
      displaced: boolean;
    };
/**
 * The forwarded procedure's own result.
 */
export type ControlPlaneCallResponse = unknown;
/**
 * Where a device's pushes go.
 */
export type PushPlatform = "apns" | "webPush";
/**
 * The control-plane procedures the service can sign for this window.
 */
export type ControlPlaneCallProcedure =
  | "device.link.start"
  | "device.link.read"
  | "device.link.confirm"
  | "device.link.cancel"
  | "device.rename"
  | "device.revoke"
  | "device.forget"
  | "device.statement.list"
  | "device.pushAddress.update"
  | "machine.rename"
  | "machine.remove"
  | "machine.remoteControl.update";
/**
 * A local request. Validate the selected procedure's own input before signing.
 */
export type ControlPlaneCallRequest =
  | {
      procedure: "device.link.start";
      /**
       * The local selection or hosted request, as appropriate.
       */
      input: EmptyPayload;
    }
  | {
      procedure: "device.link.read";
      /**
       * The local selection or hosted request, as appropriate.
       */
      input: DeviceLinkReadRequest;
    }
  | {
      procedure: "device.link.confirm";
      /**
       * The local selection or hosted request, as appropriate.
       */
      input: ConfirmLink;
    }
  | {
      procedure: "device.link.cancel";
      /**
       * The local selection or hosted request, as appropriate.
       */
      input: DeviceLinkCancelRequest;
    }
  | {
      procedure: "device.rename";
      /**
       * The local selection or hosted request, as appropriate.
       */
      input: RenameDevice;
    }
  | {
      procedure: "device.revoke";
      /**
       * The local selection or hosted request, as appropriate.
       */
      input: RevokeDevice;
    }
  | {
      procedure: "device.forget";
      /**
       * The local selection or hosted request, as appropriate.
       */
      input: DeviceForgetRequest;
    }
  | {
      procedure: "device.statement.list";
      /**
       * The local selection or hosted request, as appropriate.
       */
      input: DeviceStatementListRequest;
    }
  | {
      procedure: "device.pushAddress.update";
      /**
       * The local selection or hosted request, as appropriate.
       */
      input: DevicePushAddressUpdateRequest;
    }
  | {
      procedure: "machine.rename";
      /**
       * The local selection or hosted request, as appropriate.
       */
      input: RenameMachine;
    }
  | {
      procedure: "machine.remove";
      /**
       * The local selection or hosted request, as appropriate.
       */
      input: RemoveMachine;
    }
  | {
      procedure: "machine.remoteControl.update";
      /**
       * The local selection or hosted request, as appropriate.
       */
      input: DisableMachine;
    };
/**
 * The calling device's push address: its APNs token or its Web Push endpoint. Set
 * at link time and whenever the platform changes it. The control plane posts to a Web Push
 * endpoint, so that one is an `https:` address, never somewhere no push service lives.
 */
export type DevicePushAddressUpdateRequest =
  | {
      platform: "apns";
      /**
       * The token.
       */
      address: string;
    }
  | {
      platform: "webPush";
      /**
       * The endpoint.
       */
      address: string;
    };

/**
 * A machine card's facts. `This machine` is the reader's own comparison of `machineId`.
 */
export interface MachineEntry {
  /**
   * The machine.
   */
  machineId: MachineId;
  /**
   * Its name.
   */
  name: string;
  /**
   * Its platform.
   */
  platform: string;
  /**
   * Its service's version.
   */
  serviceVersion: string;
  /**
   * Whether the account allows Remote Control, independent of current reachability.
   */
  remoteControl: boolean;
  /**
   * Whether the machine holds its relay connection now.
   */
  reachable: boolean;
  /**
   * The end of its last relay connection; `null` while it has never connected.
   */
  lastSeenAt: WireInstant | null;
}
/**
 * A device card's facts.
 */
export interface DeviceEntry {
  /**
   * The device.
   */
  deviceId: DeviceId;
  /**
   * Its name.
   */
  name: string;
  /**
   * Its platform.
   */
  platform: string;
  /**
   * The app version once reported by the device.
   */
  appVersion: string | null;
  /**
   * Whether the device holds a relay connection now.
   */
  connected: boolean;
  /**
   * The end of its last relay connection; `null` while it has never connected.
   */
  lastSeenAt: WireInstant | null;
  /**
   * When it was linked.
   */
  linkedAt: WireInstant;
  /**
   * Whose key linked it.
   */
  linkedBy: TrustSigner;
  /**
   * The linking device's signed name at revocation, even after its card was forgotten.
   */
  revokedLinker: string | null;
  /**
   * When it was revoked; `null` while it is trusted. A revoked card sits in `Revoked`.
   */
  revokedAt: WireInstant | null;
  /**
   * The machines that have not yet fetched its revoke; each drops it when it next connects.
   */
  revokePendingOnMachineIds: MachineId[];
  /**
   * Its key kept displacing its own connection, so it is in two places at once.
   */
  seenInTwoPlaces: boolean;
}
/**
 * A passkey row's facts.
 */
export interface PasskeyEntry {
  /**
   * The passkey.
   */
  passkeyId: string;
  /**
   * The platform that holds it.
   */
  platform: string;
  /**
   * When it was added.
   */
  addedAt: WireInstant;
  /**
   * Whose key added it, so a passkey a since-revoked device added is flagged.
   */
  addedBy: TrustSigner;
}
/**
 * The list now, which the live read answers with before its first change.
 */
export interface DeviceListSnapshot {
  /**
   * The active account and current label for its passkeys.
   */
  account: AccountReadResponse;
  /**
   * The signed-in user’s WebAuthn handle, for the authenticator’s credential list.
   */
  userHandle: string;
  /**
   * The latest statement reflected in these rows, `null` only before the chain opens.
   */
  statementHead: TrustStatementHash | null;
  /**
   * The machines.
   */
  machines: MachineEntry[];
  /**
   * The devices.
   */
  devices: DeviceEntry[];
  /**
   * The passkeys.
   */
  passkeys: PasskeyEntry[];
}
/**
 * A new statement on the live read, named by its statement's kind, so a reader never meets an
 * event whose name and statement disagree.
 */
export interface DeviceStatementEvent {
  /**
   * The statement's kind.
   */
  type: TrustStatementKind;
  /**
   * The statement.
   */
  statement: TrustStatement;
}
/**
 * Read by the sign-in that opened the pairing.
 */
export interface DeviceLinkReadRequest {
  /**
   * The pairing.
   */
  pairingId: string;
}
/**
 * Only the key that redeemed the link can claim its grant.
 */
export interface DeviceLinkClaimRequest {
  /**
   * The pairing.
   */
  pairingId: string;
}
/**
 * A positive decision about the proposal shown on this machine.
 */
export interface ConfirmLink {
  /**
   * Pairing whose proposal was displayed.
   */
  pairingId: string;
  /**
   * The displayed digits. Never sent to the relay.
   */
  digits: LinkDigits;
}
/**
 * What to display while the new device opens the link.
 */
export interface StartedLink {
  /**
   * This single-use pairing.
   */
  pairingId: string;
  /**
   * When the comparison expires.
   */
  expiresAt: WireInstant;
  /**
   * Shown as text and a scan code. Never sent to the relay.
   */
  url: LinkAddress;
}
/**
 * Select an enrollment to turn off from another computer.
 */
export interface DisableMachine {
  /**
   * Selected computer.
   */
  machineId: MachineId;
  /**
   * The displayed list's verified head.
   */
  statementHead: TrustStatementHash;
}
/**
 * Remove the selected enrollment, even when its computer is offline.
 */
export interface RemoveMachine {
  /**
   * Selected computer.
   */
  machineId: MachineId;
  /**
   * The displayed list's verified head.
   */
  statementHead: TrustStatementHash;
}
/**
 * Change the name shown for one active device.
 */
export interface RenameDevice {
  /**
   * Selected device.
   */
  deviceId: DeviceId;
  /**
   * New name.
   */
  name: string;
  /**
   * The displayed list's verified head.
   */
  statementHead: TrustStatementHash;
}
/**
 * Change the name shown for one computer.
 */
export interface RenameMachine {
  /**
   * Selected computer.
   */
  machineId: MachineId;
  /**
   * New name.
   */
  name: string;
  /**
   * The displayed list's verified head.
   */
  statementHead: TrustStatementHash;
}
/**
 * End access for one active device.
 */
export interface RevokeDevice {
  /**
   * Selected device.
   */
  deviceId: DeviceId;
  /**
   * The displayed list's verified head.
   */
  statementHead: TrustStatementHash;
}
/**
 * A single-use pairing, good for 5 minutes from when it was made.
 */
export interface DeviceLinkStartResponse {
  /**
   * The pairing.
   */
  pairingId: string;
  /**
   * When it ends.
   */
  expiresAt: WireInstant;
}
/**
 * One machine key the linking side trusts, which the six digits bind.
 */
export interface TrustedMachineKey {
  /**
   * The machine.
   */
  machineId: MachineId;
  /**
   * Its identity key.
   */
  identityKey: MachineIdentityKey;
}
/**
 * What the new device needs to show the six digits: the linking side's name and key, and the
 * machine keys it trusts.
 */
export interface DeviceLinkRedeemResponse {
  /**
   * The linking side's name.
   */
  linkingName: string;
  /**
   * The linking side's identity key.
   */
  linkingKey: IdentityPublicKey;
  /**
   * Every active machine key. A linked device can remain after the last removal.
   */
  machineKeys: TrustedMachineKey[];
}
/**
 * `It matches` signs the enrollment for this pairing.
 */
export interface DeviceLinkConfirmRequest {
  /**
   * The pairing.
   */
  pairingId: string;
  /**
   * The statement.
   */
  statement: LinkStatement;
}
/**
 * `Cancel`, or `It doesn't match`: the pairing ends and nothing is linked.
 */
export interface DeviceLinkCancelRequest {
  /**
   * The pairing.
   */
  pairingId: string;
}
/**
 * A rename, as the `device.renamed` statement the renaming device signs.
 */
export interface DeviceRenameRequest {
  /**
   * The statement.
   */
  statement: DeviceRenamedStatement;
}
/**
 * A revoke, as the `device.revoked` statement the revoking device signs.
 */
export interface DeviceRevokeRequest {
  /**
   * The statement.
   */
  statement: DeviceRevokedStatement;
}
/**
 * Removes a revoked device's row; its `device.revoked` stays in the chain.
 */
export interface DeviceForgetRequest {
  /**
   * Guard the displayed revoked enrollment even if the id has since been used again.
   */
  statementHead: TrustStatementHash;
  /**
   * The device.
   */
  deviceId: DeviceId;
}
/**
 * The chain after a given statement; `null` asks for it from the start.
 */
export interface DeviceStatementListRequest {
  /**
   * The statement to start after.
   */
  after: TrustStatementHash | null;
}
/**
 * Statements in chain order.
 */
export interface DeviceStatementListResponse {
  /**
   * The statements.
   */
  statements: TrustStatement[];
}
/**
 * Statements a device has seen, handed to a machine, which verifies each against the chain it
 * holds before it keeps it.
 */
export interface DeviceStatementApplyRequest {
  /**
   * The statements, at least one.
   *
   * @minItems 1
   */
  statements: [TrustStatement, ...TrustStatement[]];
}
/**
 * One device as this machine's verified chain sees it.
 */
export interface TrustedDevice {
  /**
   * The device.
   */
  deviceId: DeviceId;
  /**
   * Its name.
   */
  name: string;
  /**
   * Its platform.
   */
  platform: string;
  /**
   * Its identity key.
   */
  identityKey: IdentityPublicKey;
  /**
   * Its channel key.
   */
  channelKey: ChannelPublicKey;
  /**
   * The statement that trusts it.
   */
  trustedBy: TrustStatementHash;
  /**
   * When its key ended; `null` while it is trusted.
   */
  revokedAt: WireInstant | null;
}
/**
 * A machine's own verified view of the trusted devices.
 */
export interface DeviceTrustedListResponse {
  /**
   * Latest statement verified by the machine in the same read as these devices.
   */
  statementHead: TrustStatementHash;
  /**
   * The devices.
   */
  devices: TrustedDevice[];
}
/**
 * A verified passkey replacement of an active key since this computer joined.
 */
export interface MachineKeyReplacement {
  /**
   * The other computer that changed keys.
   */
  machineId: MachineId;
  /**
   * Hash of the replacement statement. A rename leaves this unchanged.
   */
  statement: TrustStatementHash;
}
/**
 * A Web Push subscription's own keys (RFC 8291), base64url as the browser hands them over.
 */
export interface WebPushKeys {
  /**
   * The subscription's 65-byte P-256 public key, 87 base64url characters.
   */
  p256dh: string;
  /**
   * The subscription's 16-byte authentication secret, 22 base64url characters.
   */
  auth: string;
}
/**
 * The new device's half of the link: its keys, its name and platform, and a SHA-256 HMAC under
 * the link's secret, which never reaches the control plane.
 */
export interface DeviceLinkRedeemRequest {
  /**
   * The pairing.
   */
  pairingId: string;
  /**
   * The new installation's proposed identity.
   */
  recipient: PeerId;
  /**
   * Only a returning computer names the exact addition whose keys were removed.
   */
  previousEnrollment?: LinkPredecessor;
  /**
   * Which app is enrolling.
   */
  kind: LinkHost;
  /**
   * The device's identity key.
   */
  identityKey: IdentityPublicKey;
  /**
   * The device's channel key.
   */
  channelKey: ChannelPublicKey;
  /**
   * The device's name.
   */
  name: string;
  /**
   * The device's platform.
   */
  platform: string;
  /**
   * The device's app version.
   */
  appVersion: string;
  /**
   * The linking proof, a SHA-256 HMAC: 32 bytes.
   */
  mac: string;
}
/**
 * A device's own switches and push keys, handed to a machine on every connection and whenever one
 * changes. The machine keeps the copy only to decide before it sends, and never edits it.
 * `pushKey` is the 1,216-byte X-Wing public key a push is sealed to, standard base64.
 */
export interface DeviceNotificationSettingsUpdateRequest {
  /**
   * `Notify me outside the app`.
   */
  notifyOutsideTheApp: boolean;
  /**
   * `Show a count on the app icon`.
   */
  countOnAppIcon: boolean;
  /**
   * The kinds a notification is shown for.
   */
  kinds: NotificationKindSwitches;
  /**
   * The X-Wing public key a push is sealed to.
   */
  pushKey: string;
  /**
   * A browser's Web Push keys.
   */
  webPushKeys?: WebPushKeys;
}

export {
  validateDeviceEntry,
  validateDeviceLinkClaimResponse,
  validateDeviceLinkPending,
  validateDeviceLinkRedeemRequest,
  validateDeviceLinkRedeemResponse,
  validateDeviceLinkStartResponse,
  validateDeviceListEvent,
  validateDeviceListRowEvent,
  validateDeviceListSnapshot,
  validateDeviceStatementEvent,
  validateDeviceStatementListResponse,
  validateDeviceTrustedListResponse,
  validateLinkHost,
  validateLinkPredecessor,
  validateLinkStatement,
  validateMachineEntry,
  validatePasskeyEntry,
  validateTrustedDevice,
  validateTrustedMachineKey,
} from "./checks/device.js";

/** The methods of {@link DEVICE_CONTROL_PLANE_METHOD_DESCRIPTORS}, each with its kind. */
export interface DeviceControlPlaneMethodDescriptors {
  readonly "device.subscribe": {
    readonly method: "device.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "device.link.start": {
    readonly method: "device.link.start";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "device.link.redeem": {
    readonly method: "device.link.redeem";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "device.link.read": {
    readonly method: "device.link.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "device.link.claim": {
    readonly method: "device.link.claim";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "device.link.confirm": {
    readonly method: "device.link.confirm";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "device.link.cancel": {
    readonly method: "device.link.cancel";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "device.rename": {
    readonly method: "device.rename";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "device.revoke": {
    readonly method: "device.revoke";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "device.forget": {
    readonly method: "device.forget";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "device.statement.list": {
    readonly method: "device.statement.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "device.pushAddress.update": {
    readonly method: "device.pushAddress.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link DEVICE_CONTROL_PLANE_METHOD_DESCRIPTORS}. */
export interface DeviceControlPlaneMethodTypes {
  readonly "device.subscribe": {
    readonly params: EmptyPayload;
    readonly result: DeviceListSnapshot;
    readonly emission: DeviceListEvent;
  };
  readonly "device.link.start": {
    readonly params: EmptyPayload;
    readonly result: DeviceLinkStartResponse;
  };
  readonly "device.link.redeem": {
    readonly params: DeviceLinkRedeemRequest;
    readonly result: DeviceLinkRedeemResponse;
  };
  readonly "device.link.read": {
    readonly params: DeviceLinkReadRequest;
    readonly result: DeviceLinkPending;
  };
  readonly "device.link.claim": {
    readonly params: DeviceLinkClaimRequest;
    readonly result: DeviceLinkClaimResponse;
  };
  readonly "device.link.confirm": {
    readonly params: DeviceLinkConfirmRequest;
    readonly result: EmptyPayload;
  };
  readonly "device.link.cancel": {
    readonly params: DeviceLinkCancelRequest;
    readonly result: EmptyPayload;
  };
  readonly "device.rename": { readonly params: DeviceRenameRequest; readonly result: EmptyPayload };
  readonly "device.revoke": { readonly params: DeviceRevokeRequest; readonly result: EmptyPayload };
  readonly "device.forget": { readonly params: DeviceForgetRequest; readonly result: EmptyPayload };
  readonly "device.statement.list": {
    readonly params: DeviceStatementListRequest;
    readonly result: DeviceStatementListResponse;
  };
  readonly "device.pushAddress.update": {
    readonly params: DevicePushAddressUpdateRequest;
    readonly result: EmptyPayload;
  };
}
/** The device procedures the control plane serves. */
export const DEVICE_CONTROL_PLANE_METHOD_DESCRIPTORS: DeviceControlPlaneMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "device.subscribe": /* @__PURE__ */ Object.freeze({
      method: "device.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "device.link.start": /* @__PURE__ */ Object.freeze({
      method: "device.link.start",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "device.link.redeem": /* @__PURE__ */ Object.freeze({
      method: "device.link.redeem",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "device.link.read": /* @__PURE__ */ Object.freeze({
      method: "device.link.read",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "device.link.claim": /* @__PURE__ */ Object.freeze({
      method: "device.link.claim",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "device.link.confirm": /* @__PURE__ */ Object.freeze({
      method: "device.link.confirm",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "device.link.cancel": /* @__PURE__ */ Object.freeze({
      method: "device.link.cancel",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "device.rename": /* @__PURE__ */ Object.freeze({
      method: "device.rename",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "device.revoke": /* @__PURE__ */ Object.freeze({
      method: "device.revoke",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "device.forget": /* @__PURE__ */ Object.freeze({
      method: "device.forget",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "device.statement.list": /* @__PURE__ */ Object.freeze({
      method: "device.statement.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "device.pushAddress.update": /* @__PURE__ */ Object.freeze({
      method: "device.pushAddress.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });

/** The methods of {@link DEVICE_METHOD_DESCRIPTORS}, each with its kind. */
export interface DeviceMethodDescriptors {
  readonly "device.statement.apply": {
    readonly method: "device.statement.apply";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "device.trusted.list": {
    readonly method: "device.trusted.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "device.notificationSettings.update": {
    readonly method: "device.notificationSettings.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link DEVICE_METHOD_DESCRIPTORS}. */
export interface DeviceMethodTypes {
  readonly "device.statement.apply": {
    readonly params: DeviceStatementApplyRequest;
    readonly result: EmptyPayload;
  };
  readonly "device.trusted.list": {
    readonly params: EmptyPayload;
    readonly result: DeviceTrustedListResponse;
  };
  readonly "device.notificationSettings.update": {
    readonly params: DeviceNotificationSettingsUpdateRequest;
    readonly result: EmptyPayload;
  };
}
/** The device methods a machine's service answers over the channel. */
export const DEVICE_METHOD_DESCRIPTORS: DeviceMethodDescriptors = /* @__PURE__ */ Object.freeze({
  "device.statement.apply": /* @__PURE__ */ Object.freeze({
    method: "device.statement.apply",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "device.trusted.list": /* @__PURE__ */ Object.freeze({
    method: "device.trusted.list",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "device.notificationSettings.update": /* @__PURE__ */ Object.freeze({
    method: "device.notificationSettings.update",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
});

/** The methods of {@link CONTROL_PLANE_METHOD_DESCRIPTORS}, each with its kind. */
export interface ControlPlaneMethodDescriptors {
  readonly "controlPlane.subscribe": {
    readonly method: "controlPlane.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "controlPlane.call": {
    readonly method: "controlPlane.call";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link CONTROL_PLANE_METHOD_DESCRIPTORS}. */
export interface ControlPlaneMethodTypes {
  readonly "controlPlane.subscribe": {
    readonly params: ControlPlaneSubscribeRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: DeviceListReading;
  };
  readonly "controlPlane.call": {
    readonly params: ControlPlaneCallRequest;
    readonly result: ControlPlaneCallResponse;
  };
}
/** The methods the service answers for the window's control-plane calls. */
export const CONTROL_PLANE_METHOD_DESCRIPTORS: ControlPlaneMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "controlPlane.subscribe": /* @__PURE__ */ Object.freeze({
      method: "controlPlane.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "controlPlane.call": /* @__PURE__ */ Object.freeze({
      method: "controlPlane.call",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });
