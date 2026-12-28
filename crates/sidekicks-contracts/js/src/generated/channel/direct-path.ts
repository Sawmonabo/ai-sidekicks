// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The current channel path and direct-path setup between a device and a machine.

import type { SubscribeAcknowledgmentResponse, SubscriptionId } from "../jsonrpc/streaming.js";
import type { EmptyPayload } from "../method-descriptor.js";

/** The longest SDP offer or answer for a data channel, in code points. */
export const CHANNEL_SDP_MAX_LEN = 65536 as const;

/** The longest ICE candidate line, in code points. */
export const CHANNEL_ICE_CANDIDATE_MAX_LEN = 4096 as const;

/**
 * The carrier in use for a device's channel, independent of its relay connection.
 */
export type ChannelPath = "directLocalNetwork" | "directInternet" | "relay";

/**
 * The device's offer for a new direct path or an ICE restart.
 */
export interface ChannelDirectPathSubscribeRequest {
  /**
   * SDP without candidates. Each candidate travels separately under the subscription id.
   */
  offer: string;
}
/**
 * One complete reading of the machine's side of this ICE generation.
 */
export interface ChannelDirectPathState {
  /**
   * The machine's SDP answer.
   */
  answer: string;
  /**
   * Every candidate the machine has gathered for this generation so far.
   */
  candidates: string[];
  /**
   * The machine increases this count to ask the device to restart ICE.
   */
  restartRequests: number;
}
/**
 * One candidate from the device. A late candidate for a replaced generation is ignored.
 */
export interface ChannelDirectPathCandidateAddRequest {
  /**
   * The subscription opened by the offer.
   */
  subscriptionId: SubscriptionId;
  /**
   * One ICE candidate line.
   */
  candidate: string;
}

export {
  validateChannelDirectPathCandidateAddRequest,
  validateChannelDirectPathState,
  validateChannelDirectPathSubscribeRequest,
} from "../checks/channel/direct-path.js";

/** The methods of {@link CHANNEL_DIRECT_PATH_METHOD_DESCRIPTORS}, each with its kind. */
export interface ChannelDirectPathMethodDescriptors {
  readonly "channel.directPath.subscribe": {
    readonly method: "channel.directPath.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "channel.directPath.candidate.add": {
    readonly method: "channel.directPath.candidate.add";
    readonly procedureType: "mutation";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link CHANNEL_DIRECT_PATH_METHOD_DESCRIPTORS}. */
export interface ChannelDirectPathMethodTypes {
  readonly "channel.directPath.subscribe": {
    readonly params: ChannelDirectPathSubscribeRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: ChannelDirectPathState;
  };
  readonly "channel.directPath.candidate.add": {
    readonly params: ChannelDirectPathCandidateAddRequest;
    readonly result: EmptyPayload;
  };
}
/** Setup methods served only on the device channel. */
export const CHANNEL_DIRECT_PATH_METHOD_DESCRIPTORS: ChannelDirectPathMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "channel.directPath.subscribe": /* @__PURE__ */ Object.freeze({
      method: "channel.directPath.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "channel.directPath.candidate.add": /* @__PURE__ */ Object.freeze({
      method: "channel.directPath.candidate.add",
      procedureType: "mutation",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });
