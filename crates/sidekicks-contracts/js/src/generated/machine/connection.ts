// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// This desktop's authenticated selections.

import type { AccountSelection } from "../account/sign-in.js";
import type { ConnectionInitializeResponse } from "../jsonrpc/negotiation.js";
import type { SubscribeAcknowledgmentResponse, SubscriptionId } from "../jsonrpc/streaming.js";
import type { EmptyPayload } from "../method-descriptor.js";
import type { TrustStatementHash } from "../trust-statement.js";
import type { MachineId } from "./id.js";

/**
 * The selected machine's current state.
 */
export type MachineConnectionState =
  | {
      state: "connecting";
    }
  | {
      state: "connected";
      /**
       * Changes on every new initialization.
       */
      generation: number;
      /**
       * The selected machine's actual answer, including compatibility.
       */
      initializeResponse: ConnectionInitializeResponse;
    }
  | {
      state: "refused";
      /**
       * The refusal's wire code.
       */
      code: string;
    };

/**
 * The verified machine to select for this view.
 */
export interface MachineConnectionSubscribeRequest {
  /**
   * The target on the signed-in account.
   */
  machineId: MachineId;
  /**
   * The account that supplied this device list.
   */
  account: AccountSelection;
  /**
   * The verified statement head that authorized the selection.
   */
  statementHead: TrustStatementHash;
}
/**
 * Wake a connecting destination already held by this local transport.
 */
export interface MachineConnectionReconnectRequest {
  /**
   * The selection subscription to retry.
   */
  subscriptionId: SubscriptionId;
}

export {
  validateMachineConnectionState,
  validateMachineConnectionSubscribeRequest,
} from "../checks/machine/connection.js";

/** The methods of {@link MACHINE_CONNECTION_METHOD_DESCRIPTORS}, each with its kind. */
export interface MachineConnectionMethodDescriptors {
  readonly "machine.connection.subscribe": {
    readonly method: "machine.connection.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "machine.connection.reconnect": {
    readonly method: "machine.connection.reconnect";
    readonly procedureType: "mutation";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link MACHINE_CONNECTION_METHOD_DESCRIPTORS}. */
export interface MachineConnectionMethodTypes {
  readonly "machine.connection.subscribe": {
    readonly params: MachineConnectionSubscribeRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: MachineConnectionState;
  };
  readonly "machine.connection.reconnect": {
    readonly params: MachineConnectionReconnectRequest;
    readonly result: EmptyPayload;
  };
}
/** Local controls for selected machines. */
export const MACHINE_CONNECTION_METHOD_DESCRIPTORS: MachineConnectionMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "machine.connection.subscribe": /* @__PURE__ */ Object.freeze({
      method: "machine.connection.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "machine.connection.reconnect": /* @__PURE__ */ Object.freeze({
      method: "machine.connection.reconnect",
      procedureType: "mutation",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });
