// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The hosted account's chain opening and export.

import type { DeviceEntry } from "../device.js";
import type { WireInstant } from "../internal/wire-scalars.js";
import type { EmptyPayload } from "../method-descriptor.js";
import type { UserId } from "../session/id.js";
import type { AccountPasskeyAddedStatement, MachineAddedStatement } from "../trust-statement.js";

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
 * The account record and its device list; reading them changes nothing.
 */
export interface AccountExportResponse {
  /**
   * The account.
   */
  account: AccountRecord;
  /**
   * Its devices.
   */
  devices: DeviceEntry[];
}

/** The methods of {@link ACCOUNT_METHOD_DESCRIPTORS}, each with its kind. */
export interface AccountMethodDescriptors {
  readonly "account.chain.open": {
    readonly method: "account.chain.open";
    readonly procedureType: "mutation";
    readonly mutating: true;
  };
  readonly "account.export": {
    readonly method: "account.export";
    readonly procedureType: "query";
    readonly mutating: false;
  };
}
/** The params, result and emission types of each method of {@link ACCOUNT_METHOD_DESCRIPTORS}. */
export interface AccountMethodTypes {
  readonly "account.chain.open": {
    readonly params: AccountChainOpenRequest;
    readonly result: EmptyPayload;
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
  }),
  "account.export": /* @__PURE__ */ Object.freeze({
    method: "account.export",
    procedureType: "query",
    mutating: false,
  }),
});
