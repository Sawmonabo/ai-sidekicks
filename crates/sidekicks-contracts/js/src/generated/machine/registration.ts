// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// A machine's registration, Remote Control permission, name and certificate requests.

import type { EmptyPayload } from "../method-descriptor.js";
import type {
  MachineIdentityKey,
  MachineRemovedStatement,
  MachineRenamedStatement,
  TrustStatementHash,
} from "../trust-statement.js";
import type { MachineId } from "./id.js";

/**
 * A challenge record's value: the 43 base64url characters of a SHA-256 digest.
 */
export type CertificateChallengeValue = string;

/**
 * The service registers only while signed in and permitted to connect. Sign-in supplies the
 * initial name and only a signed rename can change it.
 */
export interface MachineRegisterRequest {
  /**
   * The machine.
   */
  machineId: MachineId;
  /**
   * The machine's identity key.
   */
  identityKey: MachineIdentityKey;
  /**
   * The machine's platform, such as `macOS 15.6`.
   */
  platform: string;
  /**
   * The service's version.
   */
  serviceVersion: string;
}
/**
 * Read the account's permission before resuming Remote Control on this machine.
 */
export interface MachineRemoteControlReadRequest {
  /**
   * The machine to check.
   */
  machineId: MachineId;
}
/**
 * Only the selected machine can opt in. Any signed-in device on the account can opt it out.
 */
export interface MachineRemoteControlUpdateRequest {
  /**
   * The machine to change.
   */
  machineId: MachineId;
  /**
   * Whether to allow Remote Control.
   */
  enabled: boolean;
  /**
   * The head used to choose another computer to disable. Null for this computer.
   */
  expectedHead: TrustStatementHash | null;
}
/**
 * The permission held by the account, including when the machine is offline.
 */
export interface MachineRemoteControlResponse {
  /**
   * Whether the account allows the machine to connect.
   */
  enabled: boolean;
}
/**
 * The latest statement the signed-in machine has verified and applied locally.
 */
export interface MachineStatementAcknowledgeRequest {
  /**
   * The account chain head that the machine has applied.
   */
  statementHead: TrustStatementHash;
}
/**
 * A rename, as the `machine.renamed` statement a trusted key signs.
 */
export interface MachineRenameRequest {
  /**
   * The signed statement.
   */
  statement: MachineRenamedStatement;
}
/**
 * A removal, as the `machine.removed` statement a trusted key signs. The machine comes back
 * only by being linked again, under a new identity key and its same id.
 */
export interface MachineRemoveRequest {
  /**
   * The signed statement.
   */
  statement: MachineRemovedStatement;
}
/**
 * A machine's short-lived DNS-01 proof. Only the relay derives its record name.
 */
export interface MachineCertificateChallengeUpdateRequest {
  /**
   * The machine on whose behalf the daemon calls.
   */
  machineId: MachineId;
  /**
   * The TXT value supplied by the ACME client.
   */
  challengeValue: CertificateChallengeValue;
  /**
   * The enrolled identity key's Ed25519 signature over [`challenge_bytes`].
   */
  machineSignature: string;
}

export { validateMachineRemoteControlResponse } from "../checks/machine/registration.js";

/** The methods of {@link MACHINE_METHOD_DESCRIPTORS}, each with its kind. */
export interface MachineMethodDescriptors {
  readonly "machine.remoteControl.read": {
    readonly method: "machine.remoteControl.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "machine.remoteControl.update": {
    readonly method: "machine.remoteControl.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "machine.register": {
    readonly method: "machine.register";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "machine.statement.acknowledge": {
    readonly method: "machine.statement.acknowledge";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "machine.rename": {
    readonly method: "machine.rename";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "machine.remove": {
    readonly method: "machine.remove";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "machine.certificateChallenge.update": {
    readonly method: "machine.certificateChallenge.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link MACHINE_METHOD_DESCRIPTORS}. */
export interface MachineMethodTypes {
  readonly "machine.remoteControl.read": {
    readonly params: MachineRemoteControlReadRequest;
    readonly result: MachineRemoteControlResponse;
  };
  readonly "machine.remoteControl.update": {
    readonly params: MachineRemoteControlUpdateRequest;
    readonly result: MachineRemoteControlResponse;
  };
  readonly "machine.register": {
    readonly params: MachineRegisterRequest;
    readonly result: EmptyPayload;
  };
  readonly "machine.statement.acknowledge": {
    readonly params: MachineStatementAcknowledgeRequest;
    readonly result: EmptyPayload;
  };
  readonly "machine.rename": {
    readonly params: MachineRenameRequest;
    readonly result: EmptyPayload;
  };
  readonly "machine.remove": {
    readonly params: MachineRemoveRequest;
    readonly result: EmptyPayload;
  };
  readonly "machine.certificateChallenge.update": {
    readonly params: MachineCertificateChallengeUpdateRequest;
    readonly result: EmptyPayload;
  };
}
/** The machine procedures the control plane serves. */
export const MACHINE_METHOD_DESCRIPTORS: MachineMethodDescriptors = /* @__PURE__ */ Object.freeze({
  "machine.remoteControl.read": /* @__PURE__ */ Object.freeze({
    method: "machine.remoteControl.read",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "machine.remoteControl.update": /* @__PURE__ */ Object.freeze({
    method: "machine.remoteControl.update",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "machine.register": /* @__PURE__ */ Object.freeze({
    method: "machine.register",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "machine.statement.acknowledge": /* @__PURE__ */ Object.freeze({
    method: "machine.statement.acknowledge",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "machine.rename": /* @__PURE__ */ Object.freeze({
    method: "machine.rename",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "machine.remove": /* @__PURE__ */ Object.freeze({
    method: "machine.remove",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "machine.certificateChallenge.update": /* @__PURE__ */ Object.freeze({
    method: "machine.certificateChallenge.update",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
});
