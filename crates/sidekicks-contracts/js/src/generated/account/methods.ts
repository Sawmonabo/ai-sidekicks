// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The hosted account's name, chain opening and export.

import type { WireInstant } from "../internal/wire-scalars.js";
import type { MachineId } from "../machine/id.js";
import type { EmptyPayload } from "../method-descriptor.js";
import type { UserId } from "../session/id.js";
import type {
  AccountPasskeyAddedStatement,
  DeviceId,
  IdentityPublicKey,
  MachineAddedStatement,
  MachineIdentityKey,
} from "../trust-statement.js";

/**
 * The signed-in machine's opening of the account's chain under its enrolled identity key.
 */
export interface AccountChainOpenRequest {
  /**
   * The first machine, signed by its own key.
   */
  machineAdded: MachineAddedStatement;
  /**
   * The first passkey, signed by that machine.
   */
  passkeyAdded: AccountPasskeyAddedStatement;
}
/**
 * The hosted identity of the signed-in person. Presence belongs to the device listing.
 */
export interface AccountReadResponse {
  /**
   * The identity on the issuing relay.
   */
  userId: UserId;
  /**
   * The name chosen by the person.
   */
  displayName: string;
}
/**
 * A name change has no target field. The verified credential selects the user.
 */
export interface AccountNameUpdateRequest {
  /**
   * The replacement name.
   */
  displayName: string;
}
/**
 * The control plane's receipt for changing the name.
 */
export interface AccountNameUpdateResponse {
  /**
   * When the control plane made the change.
   */
  updatedAt: WireInstant;
}
/**
 * The account's own record, as the control plane keeps it.
 */
export interface AccountRecord {
  /**
   * The person.
   */
  userId: UserId;
  /**
   * When the account was made.
   */
  createdAt: WireInstant;
  /**
   * The person's display name.
   */
  displayName: string;
}
/**
 * The hosted machine registration, independent of whether the machine is online.
 */
export interface ExportedMachine {
  /**
   * Registered machine id.
   */
  machineId: MachineId;
  /**
   * Public signing key.
   */
  identityKey: MachineIdentityKey;
  /**
   * The machine's chosen name.
   */
  name: string;
  /**
   * Platform recorded at registration.
   */
  platform: string;
  /**
   * The registered service version.
   */
  serviceVersion: string;
  /**
   * Whether this account currently allows Remote Control for the machine.
   */
  remoteControl: boolean;
  /**
   * When the machine registered.
   */
  registeredAt: WireInstant;
  /**
   * Most recent stored connection time, if any.
   */
  lastConnectedAt: WireInstant | null;
}
/**
 * A device retained by the account, including any recorded revocation.
 */
export interface ExportedDevice {
  /**
   * Linked device id.
   */
  deviceId: DeviceId;
  /**
   * Public signing key.
   */
  identityKey: IdentityPublicKey;
  /**
   * Device name.
   */
  name: string;
  /**
   * Kind of device, as recorded at linking.
   */
  kind: string;
  /**
   * Platform recorded at linking.
   */
  platform: string;
  /**
   * The app version, when reported.
   */
  appVersion: string | null;
  /**
   * When it joined.
   */
  linkedAt: WireInstant;
  /**
   * The last recorded contact, if any.
   */
  lastSeenAt: WireInstant | null;
  /**
   * When this device was revoked, if applicable.
   */
  revokedAt: WireInstant | null;
}
/**
 * Public registration metadata only. The credential's key and counter stay with the verifier.
 */
export interface ExportedPasskey {
  /**
   * The public credential id.
   */
  credentialId: string;
  /**
   * The authenticator provider when the registration identified one.
   */
  providerName: string | null;
  /**
   * When the account registered this passkey.
   */
  registeredAt: WireInstant;
  /**
   * The most recent recorded sign-in with it.
   */
  lastUsedAt: WireInstant | null;
}
/**
 * The four stored parts of the caller's hosted account, captured in one read.
 */
export interface AccountExportResponse {
  /**
   * The account.
   */
  account: AccountRecord;
  /**
   * Registered computers.
   */
  machines: ExportedMachine[];
  /**
   * Linked devices.
   */
  devices: ExportedDevice[];
  /**
   * Registered passkeys.
   */
  passkeys: ExportedPasskey[];
}

export { validateAccountReadResponse } from "../checks/account/methods.js";

/** The methods of {@link ACCOUNT_METHOD_DESCRIPTORS}, each with its kind. */
export interface AccountMethodDescriptors {
  readonly "account.chain.open": {
    readonly method: "account.chain.open";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "account.read": {
    readonly method: "account.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "account.name.update": {
    readonly method: "account.name.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "account.export": {
    readonly method: "account.export";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link ACCOUNT_METHOD_DESCRIPTORS}. */
export interface AccountMethodTypes {
  readonly "account.chain.open": {
    readonly params: AccountChainOpenRequest;
    readonly result: EmptyPayload;
  };
  readonly "account.read": { readonly params: EmptyPayload; readonly result: AccountReadResponse };
  readonly "account.name.update": {
    readonly params: AccountNameUpdateRequest;
    readonly result: AccountNameUpdateResponse;
  };
  readonly "account.export": {
    readonly params: EmptyPayload;
    readonly result: AccountExportResponse;
  };
}
/** The hosted account's procedures the control plane serves. */
export const ACCOUNT_METHOD_DESCRIPTORS: AccountMethodDescriptors = /* @__PURE__ */ Object.freeze({
  "account.chain.open": /* @__PURE__ */ Object.freeze({
    method: "account.chain.open",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "account.read": /* @__PURE__ */ Object.freeze({
    method: "account.read",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "account.name.update": /* @__PURE__ */ Object.freeze({
    method: "account.name.update",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "account.export": /* @__PURE__ */ Object.freeze({
    method: "account.export",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
});
