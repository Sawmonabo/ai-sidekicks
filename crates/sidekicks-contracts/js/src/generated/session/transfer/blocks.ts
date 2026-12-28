// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Recover missing bytes of an approved session transfer.

import type { EmptyPayload } from "../../method-descriptor.js";
import type { Sha256Hex } from "../../release-manifest.js";
import type { SessionTransferId } from "../transfer.js";

/**
 * A file position, including a single entry for an empty file.
 */
export interface SessionTransferBlock {
  /**
   * Portable staging key from the operation's fixed set of payload names.
   */
  payload: string;
  /**
   * Whole file length.
   */
  size: number;
  /**
   * Zero-based chunk number within this file.
   */
  index: number;
  /**
   * SHA-256 over exactly this chunk.
   */
  digest: Sha256Hex;
  /**
   * SHA-256 over the entire payload, present on its last entry only.
   */
  whole?: Sha256Hex;
}
/**
 * The final page's digest commits to all earlier pages. Present pages last to first.
 */
export interface SessionTransferInventoryRequest {
  /**
   * Original reservation.
   */
  transferId: SessionTransferId;
  /**
   * Zero-based page number.
   */
  number: number;
  /**
   * Total bytes before this page.
   */
  precedingBytes: number;
  /**
   * Canonical digest of the preceding page, absent only on page zero.
   */
  previous?: Sha256Hex;
  /**
   * Consecutive positions in payload and chunk order.
   *
   * @minItems 1
   * @maxItems 63
   */
  blocks: [SessionTransferBlock, ...SessionTransferBlock[]];
}
/**
 * Reconcile only a page admitted under this operation's authenticated inventory.
 */
export interface SessionTransferPage {
  /**
   * Original reservation.
   */
  transferId: SessionTransferId;
  /**
   * Zero-based page number.
   */
  number: number;
  /**
   * Canonical inventory page digest.
   */
  digest: Sha256Hex;
}
/**
 * One contiguous run of positions within a single page.
 */
export interface SessionTransferRange {
  /**
   * First position, inclusive.
   */
  start: number;
  /**
   * First position past this run.
   */
  end: number;
}
/**
 * Only missing or damaged positions, in order.
 */
export interface SessionTransferGapsResponse {
  /**
   * Empty for an intact page.
   *
   * @maxItems 63
   */
  missing: SessionTransferRange[];
}
/**
 * Fill one part of a missing run. Small payloads may share one attachment.
 */
export interface SessionTransferSendRequest {
  /**
   * Approved inventory page.
   */
  page: SessionTransferPage;
  /**
   * Positions whose exact lengths partition the attachment.
   */
  range: SessionTransferRange;
  /**
   * Captured bytes in order.
   */
  bytes: Uint8Array;
}

/** The methods of {@link SESSION_TRANSFER_BLOCK_METHOD_DESCRIPTORS}, each with its kind. */
export interface SessionTransferBlockMethodDescriptors {
  readonly "session.transfer.inventory": {
    readonly method: "session.transfer.inventory";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.transfer.gaps": {
    readonly method: "session.transfer.gaps";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.transfer.send": {
    readonly method: "session.transfer.send";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link SESSION_TRANSFER_BLOCK_METHOD_DESCRIPTORS}. */
export interface SessionTransferBlockMethodTypes {
  readonly "session.transfer.inventory": {
    readonly params: SessionTransferInventoryRequest;
    readonly result: EmptyPayload;
  };
  readonly "session.transfer.gaps": {
    readonly params: SessionTransferPage;
    readonly result: SessionTransferGapsResponse;
  };
  readonly "session.transfer.send": {
    readonly params: SessionTransferSendRequest;
    readonly result: EmptyPayload;
  };
}
/** Restricted to the linked machine that reserved this incoming transfer. */
export const SESSION_TRANSFER_BLOCK_METHOD_DESCRIPTORS: SessionTransferBlockMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "session.transfer.inventory": /* @__PURE__ */ Object.freeze({
      method: "session.transfer.inventory",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.transfer.gaps": /* @__PURE__ */ Object.freeze({
      method: "session.transfer.gaps",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.transfer.send": /* @__PURE__ */ Object.freeze({
      method: "session.transfer.send",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });
