import { ChannelError, type Bytes, type LaneFrame } from "@ai-sidekicks/channel";
import {
  INITIAL_LANE_CREDIT,
  MAX_CHUNK_BYTES,
  MAX_MESSAGE_BYTES,
  MAX_ATTACHMENT_BYTES,
  MAX_OPEN_LANES,
} from "@ai-sidekicks/contracts/jsonrpc/framing";
import {
  validateJsonRpcServerMessage,
  type JsonRpcServerMessage,
  type JsonRpcRequest,
  type JsonRpcNotification,
} from "@ai-sidekicks/contracts/jsonrpc/message";
import { requestUnsendable } from "#shared/daemon/forwarding.js";
import { withBytesTaken } from "#shared/daemon/attachments.js";

/** The daemon sends responses on zero and one subscription per other lane. */
export interface Delivery {
  readonly lane: number;
  readonly message: JsonRpcServerMessage;
  readonly attachments: readonly Bytes[];
  readonly closesLane: boolean;
}

/** Storage grows with received bytes, even for a declared multi-megabyte message. */
class Incoming {
  public remaining: number = INITIAL_LANE_CREDIT;
  public owed = 0;
  public closing = false;
  #body: Bytes = new Uint8Array();
  #used = 0;

  public append(part: Bytes): void {
    if (part.length > this.remaining) throw new ChannelError();
    this.remaining -= part.length;
    this.owed += part.length;
    const length = this.#used + part.length;
    if (length > this.#body.length) {
      const next = new Uint8Array(
        Math.min(
          PREFIX + MAX_MESSAGE_BYTES + MAX_ATTACHMENT_BYTES,
          Math.max(length, this.#used * 2),
        ),
      );
      next.set(this.#body);
      this.#body = next;
    }
    this.#body.set(part, this.#used);
    this.#used = length;
    if (length >= PREFIX) {
      const json = new DataView(this.#body.buffer).getUint32(0);
      if (json > MAX_MESSAGE_BYTES || length > PREFIX + json + MAX_ATTACHMENT_BYTES)
        throw new ChannelError();
    }
  }

  public discard(): void {
    this.#body = new Uint8Array();
    this.#used = 0;
    this.closing = false;
  }

  public read(lane: number): Delivery {
    const view = new DataView(this.#body.buffer, 0, this.#used);
    let offset = 0;
    const part = (): Bytes => {
      if (offset + PREFIX > view.byteLength) throw new ChannelError();
      const length = view.getUint32(offset);
      offset += PREFIX;
      const start = offset;
      offset += length;
      if (offset > view.byteLength) throw new ChannelError();
      return this.#body.subarray(start, offset);
    };
    const json = new TextDecoder("utf-8", { fatal: true }).decode(part());
    const attachments: Bytes[] = [];
    while (offset < this.#used) attachments.push(part());
    const used = new Set<number>();
    const message: unknown = JSON.parse(json, (_key: string, value: unknown) => {
      if (
        typeof value === "object" &&
        value &&
        "$bytes" in value &&
        Object.keys(value).length === 1
      ) {
        const index = value.$bytes;
        if (
          typeof index !== "number" ||
          !Number.isInteger(index) ||
          index < 0 ||
          index >= attachments.length ||
          used.has(index)
        )
          throw new ChannelError();
        used.add(index);
      }
      return value;
    });
    if (used.size !== attachments.length || !validateJsonRpcServerMessage(message))
      throw new ChannelError();
    const closesLane = this.closing;
    this.discard();
    return { lane, message, attachments, closesLane };
  }
}

/** One initialized connection owns the credit windows through every change of carrier. */
export class Lanes {
  readonly #incoming = new Map<number, Incoming>([[0, new Incoming()]]);
  readonly #grants = new Map<number, number>();
  readonly #control: Bytes[] = [];
  #credit: number = INITIAL_LANE_CREDIT;
  #partial = false;
  #highest = 0;
  #admitted = 0;
  #wake: PromiseWithResolvers<void> | undefined;

  public admit(): void {
    if (this.windows() > MAX_OPEN_LANES) throw new ChannelError();
    this.#admitted++;
  }

  public windows(): number {
    return this.#incoming.size + this.#admitted;
  }

  public queue(body: Bytes): void {
    this.#control.push(body);
    this.#wake?.resolve();
  }

  /** Lane zero cannot switch requests in the middle of a framed message. */
  public discardUnsent(): boolean {
    if (this.#partial) return false;
    this.#control.length = 0;
    // A prior answer may still need control credit before the final reply.
    for (const lane of this.#grants.keys()) if (lane !== 0) this.#grants.delete(lane);
    return true;
  }

  public close(): void {
    this.#wake?.resolve();
    this.#control.length = 0;
    this.#incoming.clear();
    this.#grants.clear();
  }

  /** A single writer drains owed credit before the next part of a request. */
  public async next(signal: AbortSignal): Promise<LaneFrame> {
    while (!signal.aborted) {
      const grant = this.#grants.entries().next().value;
      if (grant) {
        const [lane, granted] = grant;
        this.#grants.delete(lane);
        const state = this.#incoming.get(lane);
        if (!state) continue;
        state.remaining += granted;
        return { kind: "credit", lane, granted };
      }
      const message = this.#control[0];
      if (message && this.#credit) {
        const count = Math.min(this.#credit, MAX_CHUNK_BYTES, message.length);
        this.#credit -= count;
        const isEnd = count === message.length;
        this.#partial = !isEnd;
        if (isEnd) this.#control.shift();
        else this.#control[0] = message.subarray(count);
        return {
          kind: "data",
          lane: 0,
          body: message.subarray(0, count),
          isEnd,
          closesLane: false,
        };
      }
      this.#wake = Promise.withResolvers<void>();
      await this.#wake.promise;
      this.#wake = undefined;
    }
    throw new ChannelError();
  }

  /** Only the acknowledgement admits a lane. A canceled stream can close before its first value. */
  public receive(frame: LaneFrame): Delivery | undefined {
    const { lane } = frame;
    if (frame.kind === "credit") {
      if (lane !== 0 || frame.granted > INITIAL_LANE_CREDIT - this.#credit)
        throw new ChannelError();
      this.#credit += frame.granted;
      this.#wake?.resolve();
      return;
    }
    if (lane > this.#highest) {
      if (!this.#admitted) throw new ChannelError();
      if (frame.kind === "abort" && !frame.closesLane) return;
      this.#highest = lane;
      this.#admitted--;
      this.#incoming.set(lane, new Incoming());
    }
    const state = this.#incoming.get(lane);
    if (!state) {
      if (frame.kind === "abort") return;
      throw new ChannelError();
    }
    if (frame.kind === "abort") {
      state.discard();
      if (frame.closesLane) this.#close(lane);
      else this.#grant(lane, state);
      return;
    }
    state.append(frame.body);
    state.closing ||= frame.closesLane;
    if (!frame.isEnd) {
      // A body may exceed its entire window. Return partial credit only when exhausted.
      if (!state.remaining) this.#grant(lane, state);
      return;
    }
    const delivery = state.read(lane);
    if (delivery.closesLane) this.#close(lane);
    else this.#grant(lane, state);
    return delivery;
  }

  #grant(lane: number, state: Incoming): void {
    if (!state.owed) return;
    this.#grants.set(lane, (this.#grants.get(lane) ?? 0) + state.owed);
    state.owed = 0;
    this.#wake?.resolve();
  }

  #close(lane: number): void {
    if (!lane) throw new ChannelError();
    this.#incoming.delete(lane);
    this.#grants.delete(lane);
  }
}

/** Encode each attachment once, beside the JSON containing its index. */
export function encode(message: JsonRpcRequest | JsonRpcNotification): Bytes {
  const attachments: Uint8Array[] = [];
  const json = new TextEncoder().encode(JSON.stringify(withBytesTaken(message, attachments)));
  const extra = attachments.reduce((size, part) => size + PREFIX + part.byteLength, 0);
  if (json.length > MAX_MESSAGE_BYTES || extra > MAX_ATTACHMENT_BYTES) throw requestUnsendable();
  const body = new Uint8Array(PREFIX + json.length + extra);
  const view = new DataView(body.buffer);
  let offset = 0;
  for (const part of [json, ...attachments]) {
    view.setUint32(offset, part.byteLength);
    offset += PREFIX;
    body.set(part, offset);
    offset += part.byteLength;
  }
  return body;
}

const PREFIX = Uint32Array.BYTES_PER_ELEMENT;
