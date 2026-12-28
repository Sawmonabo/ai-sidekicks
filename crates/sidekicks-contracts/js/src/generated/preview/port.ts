// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The ports a machine shares with the person's other devices, and the `preview.port*` methods.

import type { Port, WireInstant } from "../internal/wire-scalars.js";
import type { SubscribeAcknowledgmentResponse, SubscriptionId } from "../jsonrpc/streaming.js";
import type { EmptyPayload } from "../method-descriptor.js";

/** The machine consumes a one-use web ticket at this path prefix. */
export const PREVIEW_PORT_TICKET_PATH = "/.well-known/sidekicks-port/" as const;

/** Random bytes encoded as lower-case hex in a port ticket. */
export const PREVIEW_PORT_TICKET_BYTES = 32 as const;

/** Maximum unacknowledged bytes in each direction on a port connection. */
export const PORT_TUNNEL_WINDOW = 262144 as const;

/** Time after a transport loss to resume a tunnel on another connection. */
export const PORT_TUNNEL_GRACE_SECONDS = 30 as const;

/** Nothing accepted the connection on the listed port. */
export const PREVIEW_PORT_UNREACHABLE_CODE = "preview.port.unreachable" as const;

/** This caller can no longer use the requested connection. */
export const PREVIEW_PORT_TUNNEL_CLOSED_CODE = "preview.portTunnel.closed" as const;

/** The requested byte position is outside the retained data. */
export const PREVIEW_PORT_TUNNEL_OFFSET_INVALID_CODE = "preview.portTunnel.offsetInvalid" as const;

/** A port added to the shared list that is on it already; nothing changes. */
export const PREVIEW_PORT_SHARE_ALREADY_EXISTS_CODE = "preview.portShare.alreadyExists" as const;

/** A forward or a web ticket asked for a port that is not on the shared list. */
export const PREVIEW_PORT_NOT_SHARED_CODE = "preview.port.notShared" as const;

/**
 * One live shared-port connection, retained across a change of transport.
 */
export type PortTunnelId = string & { readonly __brand: "PortTunnelId" };
/**
 * The serialized path, query and fragment. Only the machine supplies the origin.
 */
export type PreviewPortPath = string;

/**
 * The details both port refusals carry: the port the request named.
 */
export interface PreviewPortRefusalDetails {
  /**
   * The port.
   */
  port: Port;
}
/**
 * One shared port with what the machine knows of it: the framework discovery named, `null` where
 * it named none, and whether anything listens on it yet. A port may be shared before its server
 * starts.
 */
export interface PreviewSharedPort {
  /**
   * The port.
   */
  port: Port;
  /**
   * Bound localhost port on a receiving desktop. Only the local service adds this.
   */
  localPort?: Port;
  /**
   * The framework discovery named.
   */
  framework: string | null;
  /**
   * Whether anything listens on it.
   */
  listening: boolean;
  /**
   * When it was shared.
   */
  addedAt: WireInstant;
}
/**
 * One frame of the shared-ports list: every shared port, in the order they were added. The stream
 * sends the newest list once the reader has room, never a queue of the lists between.
 */
export interface PreviewPortShareListFrame {
  /**
   * The shared ports.
   */
  ports: PreviewSharedPort[];
}
/**
 * Names one port to share, stop sharing or forward.
 */
export interface PreviewPortRequest {
  /**
   * The port.
   */
  port: Port;
}
/**
 * The port now shared, and when.
 */
export interface PreviewPortShareAddResponse {
  /**
   * The port.
   */
  port: Port;
  /**
   * When it was shared.
   */
  addedAt: WireInstant;
}
/**
 * The port is no longer shared and every forward open on it is closed. Removing a port that is
 * not shared answers the same.
 */
export interface PreviewPortShareRemoveResponse {
  /**
   * The port.
   */
  port: Port;
  /**
   * Always `true`.
   */
  removed: true;
}
/**
 * A port forward whose socket remains open on this machine.
 */
export interface PreviewPortTunnelRequest {
  /**
   * The connection to end.
   */
  tunnelId: PortTunnelId;
}
/**
 * Resume after delivering this many bytes to the connecting application's socket.
 */
export interface PreviewPortTunnelOffset {
  /**
   * The existing connection, on the same device or machine link.
   */
  tunnelId: PortTunnelId;
  /**
   * The next byte the caller needs.
   */
  receivedOffset: number;
}
/**
 * The return stream and the position at which the caller should continue writing.
 */
export interface PreviewPortTunnelOpened {
  /**
   * This transport's stream.
   */
  subscriptionId: SubscriptionId;
  /**
   * The connection held until closed or the reconnect grace expires.
   */
  tunnelId: PortTunnelId;
  /**
   * Bytes written to the server. FIN does not advance the offset.
   */
  receivedOffset: number;
}
/**
 * The next bytes from the server, in order.
 */
export interface PreviewPortTunnelFrame {
  /**
   * First byte in this attachment.
   */
  offset: number;
  /**
   * Empty for the end of the server's output. Client input can continue.
   */
  bytes: Uint8Array;
}
/**
 * Cumulative receipt, optionally with the next attachment to write to the server.
 */
export interface PreviewPortTunnelWriteRequest {
  /**
   * The connection on this transport.
   */
  tunnelId: PortTunnelId;
  /**
   * Bytes written to the client so the machine can release its replay buffer.
   */
  receivedOffset: number;
  /**
   * First byte of the attachment. Ignored for a receipt alone.
   */
  offset: number;
  /**
   * Absent for a receipt alone. An empty attachment ends the client's output.
   */
  bytes?: Uint8Array;
}
/**
 * The commit point for the client's replay buffer.
 */
export interface PreviewPortTunnelWriteResponse {
  /**
   * Bytes written to the server, including earlier writes.
   */
  receivedOffset: number;
}
/**
 * Open the shared port at its root, or retain a link into the same development server.
 */
export interface PreviewPortTicketIssueRequest {
  /**
   * The shared port.
   */
  port: Port;
  /**
   * Kept on the machine until redemption, never embedded in the ticket.
   */
  path?: PreviewPortPath;
}
/**
 * The shared port's own web address for a browser tab, carrying a one-time ticket good for 60
 * seconds that the machine trades for a cookie scoped to the address.
 */
export interface PreviewPortTicketIssueResponse {
  /**
   * The address, always `https:`.
   */
  address: string;
}

export { validatePreviewPortTicketIssueResponse } from "../checks/preview/port.js";

/** The methods of {@link PREVIEW_PORT_METHOD_DESCRIPTORS}, each with its kind. */
export interface PreviewPortMethodDescriptors {
  readonly "preview.portShare.subscribe": {
    readonly method: "preview.portShare.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.portShare.add": {
    readonly method: "preview.portShare.add";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.portShare.remove": {
    readonly method: "preview.portShare.remove";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.portTunnel.open": {
    readonly method: "preview.portTunnel.open";
    readonly procedureType: "subscription";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.portTunnel.resume": {
    readonly method: "preview.portTunnel.resume";
    readonly procedureType: "subscription";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.portTunnel.write": {
    readonly method: "preview.portTunnel.write";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.portTunnel.close": {
    readonly method: "preview.portTunnel.close";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "preview.portTicket.issue": {
    readonly method: "preview.portTicket.issue";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link PREVIEW_PORT_METHOD_DESCRIPTORS}. */
export interface PreviewPortMethodTypes {
  readonly "preview.portShare.subscribe": {
    readonly params: EmptyPayload;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: PreviewPortShareListFrame;
  };
  readonly "preview.portShare.add": {
    readonly params: PreviewPortRequest;
    readonly result: PreviewPortShareAddResponse;
  };
  readonly "preview.portShare.remove": {
    readonly params: PreviewPortRequest;
    readonly result: PreviewPortShareRemoveResponse;
  };
  readonly "preview.portTunnel.open": {
    readonly params: PreviewPortRequest;
    readonly result: PreviewPortTunnelOpened;
    readonly emission: PreviewPortTunnelFrame;
  };
  readonly "preview.portTunnel.resume": {
    readonly params: PreviewPortTunnelOffset;
    readonly result: PreviewPortTunnelOpened;
    readonly emission: PreviewPortTunnelFrame;
  };
  readonly "preview.portTunnel.write": {
    readonly params: PreviewPortTunnelWriteRequest;
    readonly result: PreviewPortTunnelWriteResponse;
  };
  readonly "preview.portTunnel.close": {
    readonly params: PreviewPortTunnelRequest;
    readonly result: EmptyPayload;
  };
  readonly "preview.portTicket.issue": {
    readonly params: PreviewPortTicketIssueRequest;
    readonly result: PreviewPortTicketIssueResponse;
  };
}
/** The `preview.port*` methods the daemon answers. */
export const PREVIEW_PORT_METHOD_DESCRIPTORS: PreviewPortMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "preview.portShare.subscribe": /* @__PURE__ */ Object.freeze({
      method: "preview.portShare.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.portShare.add": /* @__PURE__ */ Object.freeze({
      method: "preview.portShare.add",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.portShare.remove": /* @__PURE__ */ Object.freeze({
      method: "preview.portShare.remove",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.portTunnel.open": /* @__PURE__ */ Object.freeze({
      method: "preview.portTunnel.open",
      procedureType: "subscription",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.portTunnel.resume": /* @__PURE__ */ Object.freeze({
      method: "preview.portTunnel.resume",
      procedureType: "subscription",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.portTunnel.write": /* @__PURE__ */ Object.freeze({
      method: "preview.portTunnel.write",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.portTunnel.close": /* @__PURE__ */ Object.freeze({
      method: "preview.portTunnel.close",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "preview.portTicket.issue": /* @__PURE__ */ Object.freeze({
      method: "preview.portTicket.issue",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });
