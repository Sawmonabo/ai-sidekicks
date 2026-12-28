// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Move or copy one session between linked computers.

import type { SubscribeAcknowledgmentResponse } from "../jsonrpc/streaming.js";
import type { MachineId } from "../machine/id.js";
import type { Place } from "../place.js";
import type { ProjectId } from "../project.js";
import type { ProviderAccountId } from "../provider/account/record.js";
import type { ProviderId } from "../provider/id.js";
import type { Sha256Hex } from "../release-manifest.js";
import type { GitObjectId } from "../repo/git-reads.js";
import type { RepoMountId } from "../repo/mount.js";
import type { WorkspaceTransferPreview, WorkspaceTransferSelection } from "../repo/transfer.js";
import type { DeviceId } from "../trust-statement.js";
import type { SessionId } from "./id.js";
import type { SessionTargetRequest } from "./methods.js";
import type { SessionTransferInventoryRequest } from "./transfer/blocks.js";

/**
 * One source-minted operation, retained through connection and service restarts.
 */
export type SessionTransferId = string & { readonly __brand: "SessionTransferId" };
/**
 * A move retains the session identity. A copy always gets a new one.
 */
export type SessionTransferMode = "move" | "copy";
/**
 * The last durable step. A recoverable interruption retains its step.
 */
export type SessionTransferPhase =
  | "waiting"
  | "preparing"
  | "sending"
  | "checking"
  | "opening"
  | "complete"
  | "canceled"
  | "failed";

/**
 * The source session and the linked computer to ask about.
 */
export interface SessionTransferPreviewRequest {
  /**
   * Original session.
   */
  sessionId: SessionId;
  /**
   * Intended destination.
   */
  machineId: MachineId;
  /**
   * A returning move can reuse a chat's previous execution environment.
   */
  mode: SessionTransferMode;
}
/**
 * A local credential choice, without credentials or home paths.
 */
export interface SessionTransferAccount {
  /**
   * Registered at the destination.
   */
  accountId: ProviderAccountId;
  /**
   * This provider’s current account at the destination.
   */
  isCurrent: boolean;
  /**
   * Provider-reported or user-assigned name.
   */
  label: string;
}
/**
 * One attached checkout. The receiver looks up its own root again at use.
 */
export interface SessionTransferProject {
  /**
   * Attached project.
   */
  projectId: ProjectId;
  /**
   * Exact mount, including a change of location.
   */
  repoMountId: RepoMountId;
  /**
   * Project name.
   */
  label: string;
  /**
   * Displayed checkout location.
   */
  path: string;
  /**
   * Windows or WSL placement where applicable.
   */
  place?: Place;
  /**
   * Same registered repository as the source.
   */
  matches: boolean;
  /**
   * Can accept Git history.
   */
  git: boolean;
  /**
   * A verified current commit, if applicable.
   */
  head?: GitObjectId;
}
/**
 * A read-only preview and the one id the user can confirm.
 */
export interface SessionTransferPreviewResponse {
  /**
   * Retry key for one accepted selection.
   */
  transferId: SessionTransferId;
  /**
   * Source event position seen at preview.
   */
  revision: number;
  /**
   * Native conversation provider.
   */
  provider: ProviderId;
  /**
   * True when the lead uses a fixed account on the source.
   */
  sourcePinned: boolean;
  /**
   * Eligible accounts at the receiving installation.
   *
   * @maxItems 1024
   */
  accounts: SessionTransferAccount[];
  /**
   * Attached choices. Managed chats use their own private folder.
   *
   * @maxItems 4096
   */
  projects: SessionTransferProject[];
  /**
   * The receiving computer's Windows or WSL placement for a managed chat.
   */
  chatPlace?: Place;
  /**
   * Project files offered for selection.
   */
  workspace?: WorkspaceTransferPreview;
  /**
   * A project whose changes cannot be read can still use an existing checkout.
   */
  filesUnavailable?: string;
  /**
   * The action still occupying the original.
   */
  waiting?: string;
}
/**
 * The choices confirmed by the person.
 */
export interface SessionTransferStartRequest {
  /**
   * A single accepted preview.
   */
  transferId: SessionTransferId;
  /**
   * Source log position.
   */
  revision: number;
  /**
   * The session being captured.
   */
  sessionId: SessionId;
  /**
   * Destination installation.
   */
  machineId: MachineId;
  /**
   * Destination project, absent for a managed chat.
   */
  projectId?: ProjectId;
  /**
   * Destination attachment, absent for a managed chat.
   */
  repoMountId?: RepoMountId;
  /**
   * Destination provider account.
   */
  accountId: ProviderAccountId;
  /**
   * Follow the destination provider’s current account instead of fixing an account.
   */
  followCurrent: boolean;
  /**
   * Identity and ownership policy.
   */
  mode: SessionTransferMode;
  /**
   * Selected project files, absent to use the destination checkout.
   */
  files?: WorkspaceTransferSelection;
  /**
   * Allow deferral until the active session work ends.
   */
  afterWork: boolean;
}
/**
 * The frozen capture and destination, including the actual authority checked by each end.
 */
export interface SessionTransferPlan {
  /**
   * A single accepted preview.
   */
  transferId: SessionTransferId;
  /**
   * Source log position.
   */
  revision: number;
  /**
   * The session being captured.
   */
  sessionId: SessionId;
  /**
   * Destination installation.
   */
  machineId: MachineId;
  /**
   * Destination project, absent for a managed chat.
   */
  projectId?: ProjectId;
  /**
   * Destination attachment, absent for a managed chat.
   */
  repoMountId?: RepoMountId;
  /**
   * Destination provider account.
   */
  accountId: ProviderAccountId;
  /**
   * Follow the destination provider’s current account instead of fixing an account.
   */
  followCurrent: boolean;
  /**
   * Identity and ownership policy.
   */
  mode: SessionTransferMode;
  /**
   * Selected project files, absent to use the destination checkout.
   */
  files?: WorkspaceTransferSelection;
  /**
   * Computer that accepted the request.
   */
  sourceMachineId: MachineId;
  /**
   * Device that confirmed the account choice at the source.
   */
  deviceId: DeviceId;
  /**
   * Verified source checkout and working folder for a project file selection.
   */
  sourceCheckout?: Sha256Hex;
  /**
   * The source provider. Only this provider can continue its native history.
   */
  provider: ProviderId;
  /**
   * The receiving computer's confirmed execution environment for a managed chat.
   */
  chatPlace?: Place;
  /**
   * Git objects already present at the selected destination.
   */
  destinationHead?: GitObjectId;
  /**
   * Detect a changed checkout or account even when its display name is unchanged.
   */
  destinationDigest: Sha256Hex;
}
/**
 * A specific operation, even when a later operation involves the same session.
 */
export interface SessionTransferRequest {
  /**
   * Source-minted key.
   */
  transferId: SessionTransferId;
}
/**
 * Resolve a lost reply by operation, or read the current transfer for a session.
 */
export interface SessionTransferStatusRequest {
  /**
   * The original session.
   */
  sessionId: SessionId;
  /**
   * When supplied, only this operation may answer.
   */
  transferId?: SessionTransferId;
}
/**
 * Whole progress reading. The receiver counts each verified block once.
 */
export interface SessionTransferProgress {
  /**
   * Durable operation key.
   */
  transferId: SessionTransferId;
  /**
   * Original conversation.
   */
  sessionId: SessionId;
  /**
   * Destination computer.
   */
  machineId: MachineId;
  /**
   * Session to open after activation.
   */
  destinationSessionId: SessionId;
  /**
   * Move or copy.
   */
  mode: SessionTransferMode;
  /**
   * Last durable step.
   */
  phase: SessionTransferPhase;
  /**
   * Verified bytes, including any intact blocks after a gap.
   */
  verifiedBytes: number;
  /**
   * Length of the frozen capture, zero before capture.
   */
  totalBytes: number;
  /**
   * Cancellation is still safe.
   */
  canCancel: boolean;
  /**
   * Automatic recovery has stopped.
   */
  canRetry: boolean;
  /**
   * Work still running or the remedy needed to resume.
   */
  reason?: string;
}
/**
 * Latest operation for a session, including the last settlement.
 */
export interface SessionTransferStatus {
  /**
   * Absent before the first accepted operation or after a return move.
   */
  operation?: SessionTransferProgress;
}
/**
 * Ask an authenticated peer which local choices can continue this provider.
 */
export interface SessionTransferDestinationRequest {
  /**
   * The original session, whose previous placement a move must keep.
   */
  sessionId: SessionId;
  /**
   * Only a move can reuse an existing session.
   */
  mode: SessionTransferMode;
  /**
   * Original provider.
   */
  provider: ProviderId;
  /**
   * Project sessions need an attached checkout.
   */
  project: boolean;
  /**
   * A digest of the canonical repository identity, never a remote URL.
   */
  repository?: Sha256Hex;
  /**
   * Recheck only this checkout at confirmation.
   */
  selected?: RepoMountId;
}
/**
 * Registered choices, never arbitrary paths accepted from a peer.
 */
export interface SessionTransferDestinationResponse {
  /**
   * Local accounts on this provider.
   *
   * @maxItems 1024
   */
  accounts: SessionTransferAccount[];
  /**
   * Attached projects on this computer.
   *
   * @maxItems 4096
   */
  projects: SessionTransferProject[];
  /**
   * Windows or WSL placement for a managed chat on this computer.
   */
  chatPlace?: Place;
}
/**
 * Record an inert incoming capture under its original machine grant.
 */
export interface SessionTransferPrepareRequest {
  /**
   * Exact selection.
   */
  plan: SessionTransferPlan;
  /**
   * Session to publish. Equal to the original only for Move.
   */
  destinationSessionId: SessionId;
  /**
   * Successive ownership revision, independent of the event position.
   */
  ownershipRevision: number;
  /**
   * This page commits the inventory length, final positions and preceding digest chain.
   */
  finalPage: SessionTransferInventoryRequest;
  /**
   * Required staging bytes.
   */
  totalBytes: number;
}
/**
 * Durable destination receipt. Missing cannot be interpreted as canceled after cutover.
 */
export interface SessionTransferReceiptResponse {
  /**
   * The step actually reached by this operation at the receiver.
   */
  phase?: SessionTransferPhase;
}

/** The methods of {@link SESSION_TRANSFER_METHOD_DESCRIPTORS}, each with its kind. */
export interface SessionTransferMethodDescriptors {
  readonly "session.transfer.preview": {
    readonly method: "session.transfer.preview";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.transfer.start": {
    readonly method: "session.transfer.start";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.transfer.status": {
    readonly method: "session.transfer.status";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.transfer.subscribe": {
    readonly method: "session.transfer.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.transfer.cancel": {
    readonly method: "session.transfer.cancel";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.transfer.retry": {
    readonly method: "session.transfer.retry";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link SESSION_TRANSFER_METHOD_DESCRIPTORS}. */
export interface SessionTransferMethodTypes {
  readonly "session.transfer.preview": {
    readonly params: SessionTransferPreviewRequest;
    readonly result: SessionTransferPreviewResponse;
  };
  readonly "session.transfer.start": {
    readonly params: SessionTransferStartRequest;
    readonly result: SessionTransferStatus;
  };
  readonly "session.transfer.status": {
    readonly params: SessionTransferStatusRequest;
    readonly result: SessionTransferStatus;
  };
  readonly "session.transfer.subscribe": {
    readonly params: SessionTargetRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: SessionTransferStatus;
  };
  readonly "session.transfer.cancel": {
    readonly params: SessionTransferRequest;
    readonly result: SessionTransferStatus;
  };
  readonly "session.transfer.retry": {
    readonly params: SessionTransferRequest;
    readonly result: SessionTransferStatus;
  };
}
/** Controls for the original conversation. */
export const SESSION_TRANSFER_METHOD_DESCRIPTORS: SessionTransferMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "session.transfer.preview": /* @__PURE__ */ Object.freeze({
      method: "session.transfer.preview",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.transfer.start": /* @__PURE__ */ Object.freeze({
      method: "session.transfer.start",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.transfer.status": /* @__PURE__ */ Object.freeze({
      method: "session.transfer.status",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.transfer.subscribe": /* @__PURE__ */ Object.freeze({
      method: "session.transfer.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.transfer.cancel": /* @__PURE__ */ Object.freeze({
      method: "session.transfer.cancel",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.transfer.retry": /* @__PURE__ */ Object.freeze({
      method: "session.transfer.retry",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });

/** The methods of {@link SESSION_TRANSFER_PEER_METHOD_DESCRIPTORS}, each with its kind. */
export interface SessionTransferPeerMethodDescriptors {
  readonly "session.transfer.destination": {
    readonly method: "session.transfer.destination";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.transfer.prepare": {
    readonly method: "session.transfer.prepare";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.transfer.verify": {
    readonly method: "session.transfer.verify";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.transfer.activate": {
    readonly method: "session.transfer.activate";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.transfer.receipt": {
    readonly method: "session.transfer.receipt";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.transfer.discard": {
    readonly method: "session.transfer.discard";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link SESSION_TRANSFER_PEER_METHOD_DESCRIPTORS}. */
export interface SessionTransferPeerMethodTypes {
  readonly "session.transfer.destination": {
    readonly params: SessionTransferDestinationRequest;
    readonly result: SessionTransferDestinationResponse;
  };
  readonly "session.transfer.prepare": {
    readonly params: SessionTransferPrepareRequest;
    readonly result: SessionTransferReceiptResponse;
  };
  readonly "session.transfer.verify": {
    readonly params: SessionTransferRequest;
    readonly result: SessionTransferReceiptResponse;
  };
  readonly "session.transfer.activate": {
    readonly params: SessionTransferRequest;
    readonly result: SessionTransferReceiptResponse;
  };
  readonly "session.transfer.receipt": {
    readonly params: SessionTransferRequest;
    readonly result: SessionTransferReceiptResponse;
  };
  readonly "session.transfer.discard": {
    readonly params: SessionTransferRequest;
    readonly result: SessionTransferReceiptResponse;
  };
}
/** Machine endpoints are unavailable through the desktop proxy. */
export const SESSION_TRANSFER_PEER_METHOD_DESCRIPTORS: SessionTransferPeerMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "session.transfer.destination": /* @__PURE__ */ Object.freeze({
      method: "session.transfer.destination",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.transfer.prepare": /* @__PURE__ */ Object.freeze({
      method: "session.transfer.prepare",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.transfer.verify": /* @__PURE__ */ Object.freeze({
      method: "session.transfer.verify",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.transfer.activate": /* @__PURE__ */ Object.freeze({
      method: "session.transfer.activate",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.transfer.receipt": /* @__PURE__ */ Object.freeze({
      method: "session.transfer.receipt",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.transfer.discard": /* @__PURE__ */ Object.freeze({
      method: "session.transfer.discard",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });
