import type { StreamEvent } from "@ai-sidekicks/client-sdk";
import {
  STREAM_BEHIND_MAX_BYTES,
  STREAM_BEHIND_MAX_EVENTS,
  type SubscribeAcknowledgmentResponse,
} from "@ai-sidekicks/contracts/jsonrpc/streaming";

import { AGENT_DEFINITION_STREAM, DIFF_STREAM } from "#shared/daemon/streams.js";
import type { ClientHelperAnswer } from "#shared/daemon/port-message.js";
import type { ClientHelperDaemonClient } from "./addon.js";
import type { ClientHelperChannelKind } from "./method-allowlist.js";

/** One request on one port. Reusing its number never transfers its pending work. */
export interface HeldCall {
  readonly method: string;
  readonly canAbandon: boolean;
  readonly lifetime: AbortController;
  addon?: { readonly client: ClientHelperDaemonClient; readonly callId: number };
}

/** One subscription. Only its current frame may wait on main for a file token. */
export class HeldStream {
  public readonly lifetime: AbortController = new AbortController();
  public addon?: { readonly client: ClientHelperDaemonClient; readonly streamId: number };
  public isOpened = false;
  #owner?: SubscribeAcknowledgmentResponse;
  public hasOverflowed = false;
  public current: StreamEvent | undefined;
  readonly #behind: { readonly event: StreamEvent; readonly bytes: number }[] = [];
  #bytes = 0;

  public constructor(
    public readonly method: string,
    public readonly params: unknown,
  ) {}

  /** Bind paged results to the actual acknowledgment on this port. */
  public acknowledge(json: string): void {
    if (this.method === DIFF_STREAM || this.method === AGENT_DEFINITION_STREAM)
      this.#owner = JSON.parse(json) as SubscribeAcknowledgmentResponse;
  }

  public owns(method: string, id: unknown): boolean {
    return (
      this.method === method &&
      this.isOpened &&
      this.#owner !== undefined &&
      this.#owner.subscriptionId === id
    );
  }

  /** Start delivery only for the first ready frame. After a gap, keep just the ordered prefix. */
  public accept(event: StreamEvent): boolean {
    if (this.hasOverflowed) return false;
    if (!this.current) {
      this.current = event;
      return this.isOpened;
    }
    this.hasOverflowed = !this.#buffer(event);
    return false;
  }

  // Allow one full wire frame. Bound what can accumulate behind it while waiting for the
  // acknowledgment or a token, including each attachment's length and contents.
  #buffer(event: StreamEvent): boolean {
    if (this.#behind.length >= STREAM_BEHIND_MAX_EVENTS) return false;
    let bytes = 0;
    if (event.value) {
      bytes = Buffer.byteLength(event.value.json);
      for (const attachment of event.value.attachments) {
        bytes += Uint32Array.BYTES_PER_ELEMENT + attachment.byteLength;
      }
    } else if (event.error !== undefined) {
      bytes = Buffer.byteLength(JSON.stringify(event.error));
    }
    if (this.#bytes + bytes > STREAM_BEHIND_MAX_BYTES) return false;
    this.#behind.push({ event, bytes });
    this.#bytes += bytes;
    return true;
  }

  public advance(): void {
    const next = this.#behind.shift();
    this.current = next?.event;
    if (next) this.#bytes -= next.bytes;
  }

  public release(): void {
    this.lifetime.abort();
    this.current = undefined;
    this.#behind.length = 0;
    this.#bytes = 0;
  }
}

/** The calls and subscriptions owned by main or a single window port. */
export class Channel {
  public readonly calls: Map<number, HeldCall> = new Map();
  public readonly streams: Map<number, HeldStream> = new Map();
  public isClosed = false;

  public constructor(
    public readonly windowId: number | undefined,
    public readonly post: (answer: ClientHelperAnswer) => void,
  ) {}

  public get kind(): ClientHelperChannelKind {
    return this.windowId === undefined ? "main" : "window";
  }

  /** Bind a page or write to the actual subscription acknowledged on this port. */
  public admits(method: string, params: unknown): boolean {
    let owner: string;
    switch (method) {
      case "git.diff.page":
        owner = DIFF_STREAM;
        break;
      case "agent.definition.page":
      case "agent.definition.list":
      case "agent.definition.create":
      case "agent.definition.update":
      case "agent.definition.import":
        owner = AGENT_DEFINITION_STREAM;
        break;
      default:
        return true;
    }
    if (!params || typeof params !== "object" || !("subscriptionId" in params)) return false;
    for (const stream of this.streams.values()) {
      if (stream.owns(owner, params.subscriptionId)) return true;
    }
    return false;
  }

  public settleCall(callId: number, held: HeldCall, answer: ClientHelperAnswer): void {
    if (this.calls.get(callId) !== held) return;
    this.calls.delete(callId);
    if (!this.isClosed) this.post(answer);
  }

  public cancelCall(callId: number): void {
    const held = this.calls.get(callId);
    if (!held) return;
    // Closing a port drops unsent work. A dispatched write still settles, including any
    // cleanup for attachments the daemon copied. An explicit cancel can only withdraw a read.
    if (!held.canAbandon && (!this.isClosed || held.addon)) return;
    this.calls.delete(callId);
    held.lifetime.abort();
    held.addon?.client.cancelCall(held.addon.callId);
  }

  public releaseStream(streamId: number, expected?: HeldStream): HeldStream | undefined {
    const held = this.streams.get(streamId);
    if (!held || (expected && held !== expected)) return undefined;
    this.streams.delete(streamId);
    held.release();
    return held;
  }
}
