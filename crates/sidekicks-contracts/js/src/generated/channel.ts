// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The channel's profile offer, answer, message limits and carrier controls.

import type { MachineId } from "./machine/id.js";
import type { DeviceId } from "./trust-statement.js";

/** The channel frame format this build speaks. */
export const CHANNEL_VERSION = 1 as const;

/** The profiles this build runs, in order of preference. */
export const CHANNEL_PROFILES = [
  "Noise_KK_25519_AESGCM_SHA256",
  "Noise_KK_25519_ChaChaPoly_SHA256",
] as const;

/** Maximum bytes in one whole carrier message, including any seal. */
export const CHANNEL_MESSAGE_BYTES = 65535 as const;

/** Bytes the Noise transport adds to a plaintext frame. */
export const CHANNEL_TAG_BYTES = 16 as const;

/** Seconds between fresh KK handshakes on each open carrier. */
export const CHANNEL_REKEY_SECONDS = 600 as const;

/** The initial handshake message's prefix. */
export const CHANNEL_HANDSHAKE = 0 as const;

/** The prefix of a fresh KK message sealed under the current keys. */
export const CHANNEL_REKEY = 128 as const;

/** The entire plaintext of a sealed cut-over. */
export const CHANNEL_CUT_OVER = 129 as const;

/**
 * The link that authenticates one end of a channel. A desktop connects under its machine
 * registration. A linked web client or phone uses its device registration.
 */
export type PeerId =
  | {
      kind: "device";
      /**
       * Its link in the account's verified chain.
       */
      deviceId: DeviceId;
    }
  | {
      kind: "machine";
      /**
       * Its registration in the account's verified chain.
       */
      machineId: MachineId;
    };
/**
 * One profile this build runs.
 */
export type ChannelProfile = "Noise_KK_25519_AESGCM_SHA256" | "Noise_KK_25519_ChaChaPoly_SHA256";
/**
 * A Noise protocol name, which a device may offer whether or not this build runs it.
 */
export type NoiseProtocolName = string;

/**
 * The connection's first frame: every profile the device runs, in its order of preference, each
 * once. A profile this build does not know is still a valid offer, which an older machine skips.
 */
export interface ChannelOffer {
  /**
   * The channel frame format the device speaks.
   */
  channelVersion: number;
  /**
   * The profiles, in the device's order of preference.
   *
   * @minItems 1
   * @maxItems 16
   */
  profiles:
    | [NoiseProtocolName]
    | [NoiseProtocolName, NoiseProtocolName]
    | [NoiseProtocolName, NoiseProtocolName, NoiseProtocolName]
    | [NoiseProtocolName, NoiseProtocolName, NoiseProtocolName, NoiseProtocolName]
    | [
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
      ]
    | [
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
      ]
    | [
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
      ]
    | [
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
      ]
    | [
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
      ]
    | [
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
      ]
    | [
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
      ]
    | [
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
      ]
    | [
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
      ]
    | [
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
      ]
    | [
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
      ]
    | [
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
        NoiseProtocolName,
      ];
}
/**
 * The machine's answer: the first offered profile it also runs.
 */
export interface ChannelAnswer {
  /**
   * The profile both ends run.
   */
  profile: ChannelProfile;
}

export { validateChannelAnswer, validateChannelProfile, validatePeerId } from "./checks/channel.js";
