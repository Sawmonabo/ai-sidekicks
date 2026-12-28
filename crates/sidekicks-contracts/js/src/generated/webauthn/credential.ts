// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The signed-in account's passkey activation and removal.

import type { EmptyPayload } from "../method-descriptor.js";
import type {
  AccountPasskeyAddedStatement,
  AccountPasskeyRemovedStatement,
} from "../trust-statement.js";
import type { WebAuthnTransactionId } from "./ceremony.js";

/**
 * The passkey being removed. A missing or foreign key always answers as removed.
 */
export type WebAuthnCredentialRevokeRequest =
  | {
      passkeyId: string;
    }
  | {
      statement: AccountPasskeyRemovedStatement;
    };

/**
 * Publish the key the registration verifier returned with its signed addition.
 */
export interface WebAuthnCredentialActivateRequest {
  /**
   * The original registration transaction.
   */
  transactionId: WebAuthnTransactionId;
  /**
   * The device's addition over the attested key and current chain head.
   */
  statement: AccountPasskeyAddedStatement;
}

/** The methods of {@link WEBAUTHN_CREDENTIAL_METHOD_DESCRIPTORS}, each with its kind. */
export interface WebauthnCredentialMethodDescriptors {
  readonly "webauthn.credential.activate": {
    readonly method: "webauthn.credential.activate";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "webauthn.credential.revoke": {
    readonly method: "webauthn.credential.revoke";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link WEBAUTHN_CREDENTIAL_METHOD_DESCRIPTORS}. */
export interface WebauthnCredentialMethodTypes {
  readonly "webauthn.credential.activate": {
    readonly params: WebAuthnCredentialActivateRequest;
    readonly result: EmptyPayload;
  };
  readonly "webauthn.credential.revoke": {
    readonly params: WebAuthnCredentialRevokeRequest;
    readonly result: EmptyPayload;
  };
}
/** The signed-in passkey changes, one POST at each method name. */
export const WEBAUTHN_CREDENTIAL_METHOD_DESCRIPTORS: WebauthnCredentialMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "webauthn.credential.activate": /* @__PURE__ */ Object.freeze({
      method: "webauthn.credential.activate",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "webauthn.credential.revoke": /* @__PURE__ */ Object.freeze({
      method: "webauthn.credential.revoke",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });
