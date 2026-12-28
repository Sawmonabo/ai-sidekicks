// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Signed relay negotiation and the live WebSocket's control messages.

import type { MachineId } from "../machine/id.js";
import type { Hostname } from "../relay.js";

/** Public upgrade path followed by the caller and machine's URL-safe assertion. */
export const RELAY_CONNECT_PATH = "/relay.connect/" as const;

/** First WebSocket subprotocol value and the only value the server echoes. */
export const RELAY_SUBPROTOCOL = "paseto-v4" as const;

/** Lifetime of an issued relay token in seconds. */
export const RELAY_TOKEN_SECONDS = 300 as const;

/** Maximum wait for the WebSocket upgrade within the token's lifetime. */
export const RELAY_UPGRADE_SECONDS = 10 as const;

/** Maximum wait for the relay to answer a network change probe. */
export const RELAY_NETWORK_PONG_SECONDS = 5 as const;

/** Bytes from the machine id's SHA-256 digest in its delegated DNS label. */
export const RELAY_MACHINE_LABEL_BYTES = 16 as const;

/** Longest relay domain which can delegate a machine zone. */
export const RELAY_DOMAIN_MAX_LEN = 204 as const;

/** Text sent over an otherwise idle WebSocket. */
export const RELAY_PING = "ping" as const;

/** Text the forwarding service returns without waking the machine. */
export const RELAY_PONG = "pong" as const;

/** Seconds of idle sending before the next keepalive. */
export const RELAY_IDLE_SECONDS = 15 as const;

/** Seconds without reachability evidence before the relay connection expires. */
export const RELAY_SILENCE_SECONDS = 45 as const;

/** The machine changed forwarding objects. */
export const RELAY_MOVED = 4000 as const;

/** A newer connection displaced this one. */
export const RELAY_DISPLACED = 4001 as const;

/** The issuer reports a permission change. Recheck before changing local settings. */
export const RELAY_PERMISSION_CHANGED = 4002 as const;

/** The machine closed the device's channel with a wire refusal. */
export const RELAY_CHANNEL_REFUSED = 4003 as const;

/** The refusal codes a device may accept on that close. */
export const RELAY_CHANNEL_REFUSALS = [
  "channel.noCommonProfile",
  "channel.decryptionFailed",
] as const;

/**
 * A short-lived signed credential used only at the WebSocket upgrade.
 */
export type RelayConnectionToken = string;

/**
 * The target and ordered transports offered by this caller.
 */
export interface RelayNegotiationRequest {
  /**
   * The registration to reach, or this computer's own for its listening socket.
   */
  machineId: MachineId;
  /**
   * Future transport names can accompany a transport the server recognizes.
   *
   * @minItems 1
   * @maxItems 16
   */
  transportPreferences:
    | [string]
    | [string, string]
    | [string, string, string]
    | [string, string, string, string]
    | [string, string, string, string, string]
    | [string, string, string, string, string, string]
    | [string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
      ];
}
/**
 * One answer to one negotiation. Use neither token nor endpoint on a later connection.
 */
export interface RelayNegotiationResponse {
  /**
   * A WSS endpoint on the control plane's origin.
   */
  relayEndpoint: string;
  /**
   * The routing name on the Workers relay. The single-process relay omits this.
   */
  forwardingObject?: string;
  /**
   * The exact shared-port DNS zone, only for an enabled machine on a delegated relay.
   */
  webPortZone?: Hostname;
  /**
   * The direct path's STUN server, as host:port.
   */
  stunAddress: string;
  /**
   * The ordered transport selected from the offer.
   */
  transportProtocol: "websocket";
  /**
   * An account-issued token for this caller and machine.
   */
  connectionToken: RelayConnectionToken;
  /**
   * Time until expiry, in seconds.
   */
  ttl: number;
}

export {
  validateRelayConnectionToken,
  validateRelayNegotiationResponse,
} from "../checks/relay/negotiation.js";

/** The methods of {@link RELAY_CONTROL_PLANE_METHOD_DESCRIPTORS}, each with its kind. */
export interface RelayControlPlaneMethodDescriptors {
  readonly "relay.negotiate": {
    readonly method: "relay.negotiate";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link RELAY_CONTROL_PLANE_METHOD_DESCRIPTORS}. */
export interface RelayControlPlaneMethodTypes {
  readonly "relay.negotiate": {
    readonly params: RelayNegotiationRequest;
    readonly result: RelayNegotiationResponse;
  };
}
/** Signed control-plane operations, separate from local relay controls. */
export const RELAY_CONTROL_PLANE_METHOD_DESCRIPTORS: RelayControlPlaneMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "relay.negotiate": /* @__PURE__ */ Object.freeze({
      method: "relay.negotiate",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });
