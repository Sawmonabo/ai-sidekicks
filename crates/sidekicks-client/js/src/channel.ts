// One ordered carrier and one set of live keys. Closing a channel also invalidates any
// outstanding WebCrypto result. No key or nonce can move to a replacement carrier.
import {
  CHANNEL_HANDSHAKE,
  CHANNEL_MESSAGE_BYTES,
  CHANNEL_PROFILES,
  CHANNEL_REKEY,
  CHANNEL_REKEY_SECONDS,
  CHANNEL_VERSION,
  validateChannelAnswer,
  type ChannelAnswer,
  type ChannelOffer,
} from "@ai-sidekicks/contracts/channel";
import { RELAY_SILENCE_SECONDS } from "@ai-sidekicks/contracts/relay/negotiation";

import { ChannelError, type Bytes } from "./cipher.js";
import { decode, encode, type ChannelFrame } from "./frame.js";
import {
  Handshake,
  join,
  publicBytes,
  type Binding,
  type ChannelLinks,
  type DeviceKey,
  type Transport,
} from "./handshake.js";

const HANDSHAKE_WAIT_MS = RELAY_SILENCE_SECONDS * 1000;

/** Consume one result in order. Send the opening message before taking another write. */
export type Received =
  | { kind: "send"; message: Bytes }
  | { kind: "ready" }
  | { kind: "message"; frame: ChannelFrame };

type Phase =
  | { kind: "offered"; offer: Bytes; key: DeviceKey }
  | { kind: "handshake"; binding: Binding; pending: Handshake }
  | { kind: "open"; binding: Binding; active: Transport; pending?: Handshake };

/** The connecting device's end of Noise KK. Serialize operations on the owning carrier,
 * arm the deadline even when idle and call close on disconnection or loss of either link. */
export class DeviceChannel {
  readonly #links: ChannelLinks;
  readonly #current: (links: ChannelLinks) => boolean;
  #phase: Phase | undefined;
  #deadline = performance.now() + HANDSHAKE_WAIT_MS;
  #busy = false;
  #closed = false;

  private constructor(
    links: ChannelLinks,
    current: (links: ChannelLinks) => boolean,
    phase: Phase,
  ) {
    this.#links = links;
    this.#current = current;
    this.#phase = phase;
  }

  /** Both carriers and any restored relay use the original certified identities. */
  static pin(links: ChannelLinks): ChannelLinks {
    return Object.freeze({
      device: Object.freeze({
        deviceId: links.device.deviceId,
        channelKey: Object.freeze({ ...links.device.channelKey }),
      }),
      machine: Object.freeze({
        machineId: links.machine.machineId,
        channelKey: Object.freeze({ ...links.machine.channelKey }),
      }),
    });
  }

  /** The host checks both original IDs and both certified keys for the carrier's lifetime. */
  static offer(
    pins: ChannelLinks,
    key: DeviceKey,
    current: (links: ChannelLinks) => boolean,
  ): { channel: DeviceChannel; message: Bytes } {
    if (!current(pins)) throw new ChannelError();
    const offer: ChannelOffer = {
      channelVersion: CHANNEL_VERSION,
      profiles: [...CHANNEL_PROFILES],
    };
    const message = new TextEncoder().encode(JSON.stringify(offer));
    const channel = new DeviceChannel(pins, current, {
      kind: "offered",
      offer: message.slice(),
      key,
    });
    return { channel, message };
  }

  /** Absolute performance.now() time in milliseconds for the next onDeadline call. */
  get deadline(): number {
    return this.#deadline;
  }

  /** A renewal gets the same grace interval as the opening handshake. */
  get expires(): number {
    const phase = this.#phase;
    return phase?.kind === "open" && !phase.pending
      ? this.#deadline + HANDSHAKE_WAIT_MS
      : this.#deadline;
  }

  /** Recheck both pinned links before publishing an async result or using the device key. */
  authorized(): ChannelLinks {
    if (this.#closed || !this.#current(this.#links)) throw new ChannelError();
    return this.#links;
  }

  /** Pause outgoing frames at renewal, but keep reading the preceding traffic. */
  get writable(): boolean {
    return (
      !this.#busy &&
      this.#phase?.kind === "open" &&
      !this.#phase.pending &&
      performance.now() < this.#deadline
    );
  }

  /** Start a fresh handshake, ignore a superseded timer, or close after a missed reply. */
  async onDeadline(): Promise<Bytes | undefined> {
    return this.#advance(async (phase) => {
      if (performance.now() < this.#deadline) return undefined;
      if (phase.kind !== "open" || phase.pending) throw new ChannelError();
      const { pending, message } = await Handshake.start(phase.binding, CHANNEL_REKEY);
      if (this.#closed) {
        pending.close();
        throw new ChannelError();
      }
      phase.pending = pending;
      this.#deadline += HANDSHAKE_WAIT_MS;
      return phase.active.send.apply(message);
    });
  }

  /** Process a complete inbound carrier message. No lane data leaves an unverified channel. */
  async receive(message: Bytes): Promise<Received> {
    return this.#advance<Received>(async (phase) => {
      if (!message.length || message.length > CHANNEL_MESSAGE_BYTES) throw new ChannelError();
      if (phase.kind === "offered") {
        const { profile } = readAnswer(message);
        const binding: Binding = {
          profile,
          prologue: join(phase.offer, message),
          key: phase.key,
          authorize: () => this.authorized(),
          device: publicBytes(this.#links.device.channelKey),
          machine: publicBytes(this.#links.machine.channelKey),
        };
        const start = await Handshake.start(binding, CHANNEL_HANDSHAKE);
        this.#phase = { kind: "handshake", binding, pending: start.pending };
        return { kind: "send", message: start.message };
      }

      const plain =
        phase.kind === "open" ? await phase.active.receive.apply(message) : message.slice();
      if (phase.kind === "open" && plain[0] !== CHANNEL_REKEY) {
        return { kind: "message", frame: decode(plain) };
      }
      if (!phase.pending) throw new ChannelError();
      const kind = phase.kind === "open" ? CHANNEL_REKEY : CHANNEL_HANDSHAKE;
      const active = await phase.pending.finish(kind, plain);
      // The authenticated renewal reply is the final read under the old keys.
      if (phase.kind === "open") retire(phase.active);
      this.#phase = { kind: "open", binding: phase.binding, active };
      this.#deadline = performance.now() + CHANNEL_REKEY_SECONDS * 1000;
      return { kind: "ready" };
    });
  }

  /** Seal a frame for this carrier only. The caller must observe writable before sending. */
  async send(frame: ChannelFrame): Promise<Bytes> {
    return this.#advance(async (phase) => {
      if (phase.kind !== "open" || phase.pending) throw new ChannelError();
      return phase.active.send.apply(encode(frame));
    });
  }

  /** Forget both directions and any pending handshake. Every error ends this carrier. */
  close(): void {
    this.#closed = true;
    const phase = this.#phase;
    this.#phase = undefined;
    if (phase?.kind === "open") retire(phase.active);
    if (phase && phase.kind !== "offered") phase.pending?.close();
  }

  async #advance<T>(operation: (phase: Phase) => Promise<T>): Promise<T> {
    try {
      const phase = this.#phase;
      if (this.#busy || !phase) throw new ChannelError();
      this.#busy = true;
      const expires = this.expires;
      if (performance.now() >= expires) throw new ChannelError();
      this.authorized();
      const result = await operation(phase);
      if (performance.now() >= expires) throw new ChannelError();
      this.authorized();
      this.#busy = false;
      return result;
    } catch (failure) {
      this.close();
      throw failure instanceof ChannelError ? failure : new ChannelError();
    }
  }
}

function retire(keys: Transport): void {
  keys.send.close();
  keys.receive.close();
}

function readAnswer(message: Bytes): ChannelAnswer {
  const text = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(message);
  const answer: unknown = JSON.parse(text);
  if (!validateChannelAnswer(answer)) throw new ChannelError();
  return answer;
}
