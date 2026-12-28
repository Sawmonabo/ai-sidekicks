// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Local relay controls, key pinning and connection failures.

import type { EmptyPayload } from "./method-descriptor.js";
import type { Sha256Hex } from "./release-manifest.js";

/**
 * A DNS host name: labels of letters, digits and inner hyphens, at most 253 characters before an optional final dot.
 */
export type Hostname = string;
/**
 * The first 8 bytes of a key hash: 16 lowercase hex characters.
 */
export type SpkiPrefix = string;
/**
 * The host as serialized in a relay origin, including brackets around an IPv6 literal.
 */
export type RelayHost = string;
/**
 * Why the service could not get an answer from the relay: no connection was made, or one was
 * made and no answer came in time.
 */
export type RelayConnectionFailureReason = "unreachable" | "timedOut";

/**
 * The `relay.pin.refused` event's payload, recorded on the service's own sentinel session: the
 * relay's host and the first 8 bytes of the pinned and the presented key hashes, never a token.
 */
export interface RelayPinRefusedPayload {
  /**
   * The relay's host.
   */
  relayHost: RelayHost;
  /**
   * The start of the pinned key's hash.
   */
  pinnedSpkiPrefix: SpkiPrefix;
  /**
   * The start of the presented key's hash.
   */
  presentedSpkiPrefix: SpkiPrefix;
}
/**
 * The `data.fields` of a `relay.connectionFailed` refusal, which a sign-in's pushed request and a
 * call forwarded to the control plane both fill.
 */
export interface RelayConnectionFailedDetails {
  /**
   * Why no answer came.
   */
  reason: RelayConnectionFailureReason;
}
/**
 * `sidekicks relay repin --force`: the new key hash the person pasted becomes the pin.
 */
export interface RelayRepinRequest {
  /**
   * The full SHA-256 of the relay's new key.
   */
  spkiHash: Sha256Hex;
}

export {
  validateHostname,
  validateRelayHost,
  validateRelayPinRefusedPayload,
  validateSpkiPrefix,
} from "./checks/relay.js";

/** The methods of {@link RELAY_METHOD_DESCRIPTORS}, each with its kind. */
export interface RelayMethodDescriptors {
  readonly "relay.reconnect": {
    readonly method: "relay.reconnect";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "relay.repin": {
    readonly method: "relay.repin";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link RELAY_METHOD_DESCRIPTORS}. */
export interface RelayMethodTypes {
  readonly "relay.reconnect": { readonly params: EmptyPayload; readonly result: EmptyPayload };
  readonly "relay.repin": { readonly params: RelayRepinRequest; readonly result: EmptyPayload };
}
/** Local relay controls on this computer. */
export const RELAY_METHOD_DESCRIPTORS: RelayMethodDescriptors = /* @__PURE__ */ Object.freeze({
  "relay.reconnect": /* @__PURE__ */ Object.freeze({
    method: "relay.reconnect",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "relay.repin": /* @__PURE__ */ Object.freeze({
    method: "relay.repin",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
});
