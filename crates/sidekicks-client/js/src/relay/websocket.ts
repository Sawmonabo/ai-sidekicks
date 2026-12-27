// One negotiated device connection. Only the machine's listener uses routing envelopes.
// The channel owns ordered reads, writes and rekeying. Recovery owns the next negotiation.
import type { SiteOrigin } from "@ai-sidekicks/contracts/browser";
import { CHANNEL_MESSAGE_BYTES } from "@ai-sidekicks/contracts/channel";
import {
  RELAY_CHANNEL_REFUSALS,
  RELAY_CHANNEL_REFUSED,
  RELAY_CONNECT_PATH,
  RELAY_DISPLACED,
  RELAY_IDLE_SECONDS,
  RELAY_MOVED,
  RELAY_NETWORK_PONG_SECONDS,
  RELAY_PERMISSION_CHANGED,
  RELAY_PING,
  RELAY_PONG,
  RELAY_SILENCE_SECONDS,
  RELAY_SUBPROTOCOL,
  RELAY_TOKEN_SECONDS,
  RELAY_UPGRADE_SECONDS,
  type RelayNegotiationResponse,
  validateRelayNegotiationResponse,
} from "@ai-sidekicks/contracts/relay/negotiation";

import { ChannelError, type Bytes, type MessagePipe } from "../pipe.js";

const IDLE_MS = RELAY_IDLE_SECONDS * 1000;
const SILENCE_MS = RELAY_SILENCE_SECONDS * 1000;
// A browser WebSocket cannot pause inbound delivery. Keep at most the relay's eight
// full messages, allowing bursts of smaller frames within the same byte budget.
const MAX_INCOMING_BYTES = 8 * CHANNEL_MESSAGE_BYTES;
const MAX_INCOMING_FRAMES = 512;

/** Only displacement waits for an explicit reconnect. A move needs a fresh negotiation
 * and a permission change requires a new check with the issuer. Never forward arbitrary
 * WebSocket reasons or constructor errors, which can include a subprotocol credential. */
export class RelayError extends ChannelError {
  readonly reason:
    | "closed"
    | "lost"
    | "moved"
    | "displaced"
    | "permissionChanged"
    | "probeExpired"
    | "refused";

  constructor(reason: RelayError["reason"], refusal?: ChannelError["refusal"]) {
    super(refusal);
    this.reason = reason;
  }
}

/** Remains live through direct-path use. Closing this socket ends only this pipe. */
export interface RelaySocket extends MessagePipe {
  readonly closed: Promise<RelayError>;
  /** Called once per wake or network change, including while all data uses another pipe. */
  probe(): void;
}

/** Pass performance.now() from the start of this negotiation. Each dial needs its own
 * answer. The signal owns the upgrade and the entire lifetime of the returned socket. */
export async function openRelay(
  issuer: SiteOrigin,
  answer: RelayNegotiationResponse,
  requestedAt: number,
  signal: AbortSignal,
): Promise<RelaySocket> {
  if (signal.aborted) throw new RelayError("closed");
  if (!validateRelayNegotiationResponse(answer)) throw new RelayError("lost");
  const now = performance.now();
  const deadline = Math.min(
    now + RELAY_UPGRADE_SECONDS * 1000,
    requestedAt + Math.min(answer.ttl, RELAY_TOKEN_SECONDS) * 1000,
  );
  if (!(requestedAt >= 0 && requestedAt <= now && now < deadline)) throw new RelayError("lost");
  const socket = upgrade(issuer, answer);
  return new Connection(socket, signal, deadline).opening;
}

function upgrade(issuer: SiteOrigin, answer: RelayNegotiationResponse): WebSocket {
  const endpoint = URL.parse(answer.relayEndpoint);
  // Match the complete public route, including its one URL-safe assertion. Exclude
  // userinfo, query, fragment and alternate spellings before sending the credential.
  if (!endpoint || endpoint.protocol !== "wss:" || `https://${endpoint.host}` !== issuer)
    throw new RelayError("lost");
  const assertion = endpoint.pathname.slice(RELAY_CONNECT_PATH.length);
  if (
    !/^[A-Za-z0-9_-]+$/u.test(assertion) ||
    answer.relayEndpoint !== `wss://${endpoint.host}${RELAY_CONNECT_PATH}${assertion}`
  )
    throw new RelayError("lost");
  try {
    // The checked PASETO wire text is ASCII. Only the first protocol may be echoed.
    const token = btoa(answer.connectionToken)
      .replaceAll("+", "-")
      .replaceAll("/", "_")
      .replace(/=+$/u, "");
    return new WebSocket(endpoint, [RELAY_SUBPROTOCOL, token]);
  } catch {
    throw new RelayError("lost");
  }
}

function terminal({ code, reason }: CloseEvent): RelayError {
  switch (code) {
    case RELAY_MOVED:
      return new RelayError("moved");
    case RELAY_DISPLACED:
      return new RelayError("displaced");
    case RELAY_PERMISSION_CHANGED:
      return new RelayError("permissionChanged");
    case RELAY_CHANNEL_REFUSED: {
      const refusal = RELAY_CHANNEL_REFUSALS.find((value) => value === reason);
      if (refusal) return new RelayError("refused", refusal);
    }
  }
  return new RelayError("lost");
}

class Connection implements RelaySocket {
  readonly #socket: WebSocket;
  readonly #signal: AbortSignal;
  readonly #open = Promise.withResolvers<RelaySocket>();
  readonly opening = this.#open.promise;
  readonly #end = Promise.withResolvers<RelayError>();
  readonly closed = this.#end.promise;
  #failure: RelayError | undefined;
  #timer: number | undefined;
  #lastIn = 0;
  #lastOut = 0;
  #lastPing = 0;
  #probeBy = Infinity;
  #unanswered = 0;
  readonly #queue: Bytes[] = [];
  #queued = 0;
  #read: PromiseWithResolvers<Bytes> | undefined;
  #drain: PromiseWithResolvers<void> | undefined;
  #drainTimer: number | undefined;

  constructor(socket: WebSocket, signal: AbortSignal, deadline: number) {
    this.#socket = socket;
    this.#signal = signal;
    signal.addEventListener("abort", this.#abort, { once: true });
    socket.binaryType = "arraybuffer";
    // A failed upgrade also produces close. Let that event supply the definitive code.
    socket.onclose = (event) => this.#finish(terminal(event));
    this.#timer = setTimeout(
      () => this.#finish(new RelayError("lost")),
      deadline - performance.now(),
    );
    socket.onopen = () => {
      const now = performance.now();
      if (socket.protocol !== RELAY_SUBPROTOCOL || now >= deadline) {
        this.#finish(new RelayError("lost"));
        return;
      }
      clearTimeout(this.#timer);
      this.#lastIn = this.#lastOut = this.#lastPing = now;
      socket.onmessage = (event: MessageEvent<unknown>) => this.#receive(event.data);
      this.#schedule(now);
      this.#open.resolve(this);
    };
  }

  async receive(): Promise<Bytes> {
    if (this.#expired(performance.now())) throw await this.closed;
    if (this.#read) throw new RelayError("lost");
    const message = this.#queue.shift();
    if (message) {
      this.#queued -= message.byteLength;
      return message;
    }
    this.#read = Promise.withResolvers<Bytes>();
    return this.#read.promise;
  }

  async send(message: Bytes): Promise<void> {
    if (this.#failure) throw this.#failure;
    if (this.#drain || !message.length || message.length > CHANNEL_MESSAGE_BYTES)
      throw new RelayError("lost");
    const now = performance.now();
    // A closing socket can still deliver the terminal refusal. The independent
    // silence deadline also bounds this wait if the close event never arrives.
    if (this.#expired(now) || !this.#write(message, now)) throw await this.closed;
    if (this.#socket.bufferedAmount <= CHANNEL_MESSAGE_BYTES) return;
    // With one writer, waiting here bounds the socket to two messages plus keepalives.
    // WebSocket has no drain event. Check only until the next write fits or we close.
    const pending = Promise.withResolvers<void>();
    this.#drain = pending;
    const drain = (): void => {
      const current = performance.now();
      if (this.#expired(current)) return;
      if (current >= now + SILENCE_MS) {
        this.#finish(new RelayError("lost"));
      } else if (this.#socket.bufferedAmount <= CHANNEL_MESSAGE_BYTES) {
        this.#drain = undefined;
        pending.resolve();
      } else {
        this.#drainTimer = setTimeout(drain, 16);
      }
    };
    this.#drainTimer = setTimeout(drain, 16);
    return pending.promise;
  }

  probe(): void {
    const now = performance.now();
    if (this.#expired(now)) return;
    this.#probeBy = now + RELAY_NETWORK_PONG_SECONDS * 1000;
    if (!this.#ping(now)) return;
    clearTimeout(this.#timer);
    this.#schedule(now);
  }

  close(): void {
    this.#abort();
  }

  #receive(data: unknown): void {
    const now = performance.now();
    if (this.#expired(now)) return;
    this.#lastIn = now;
    if (data === RELAY_PONG) {
      // Browser sockets expose only text keepalives. Replies are ordered, so an
      // older idle ping's response cannot confirm a newer network change.
      if (this.#unanswered && --this.#unanswered === 0) this.#probeBy = Infinity;
    } else if (data === RELAY_PING) {
      this.#write(RELAY_PONG, now);
    } else if (
      !(data instanceof ArrayBuffer) ||
      !data.byteLength ||
      data.byteLength > CHANNEL_MESSAGE_BYTES
    ) {
      this.#finish(new RelayError("lost"));
    } else if (this.#read) {
      this.#read.resolve(new Uint8Array(data));
      this.#read = undefined;
    } else if (
      this.#queue.length >= MAX_INCOMING_FRAMES ||
      this.#queued + data.byteLength > MAX_INCOMING_BYTES
    ) {
      // Do not skip a sealed message. The whole connection must recover in order.
      this.#finish(new RelayError("lost"));
    } else {
      this.#queue.push(new Uint8Array(data));
      this.#queued += data.byteLength;
    }
  }

  #write(message: Bytes | string, now: number): boolean {
    const socket = this.#socket;
    if (socket.readyState !== WebSocket.OPEN) return false;
    try {
      socket.send(message);
      this.#lastOut = now;
      if (socket.bufferedAmount <= 2 * CHANNEL_MESSAGE_BYTES + RELAY_PING.length) return true;
    } catch {
      // Expose no browser-provided details.
    }
    this.#finish(new RelayError("lost"));
    return false;
  }

  #ping(now: number): boolean {
    this.#lastPing = now;
    this.#unanswered++;
    return this.#write(RELAY_PING, now);
  }

  #expired(now: number): boolean {
    if (this.#failure) return true;
    if (now >= this.#probeBy) this.#finish(new RelayError("probeExpired"));
    else if (now >= this.#lastIn + SILENCE_MS) this.#finish(new RelayError("lost"));
    return !!this.#failure;
  }

  #schedule(now: number): void {
    let idle = Math.max(Math.min(this.#lastIn, this.#lastOut), this.#lastPing) + IDLE_MS;
    if (now >= idle) {
      this.#ping(now);
      if (this.#failure) return;
      idle = now + IDLE_MS;
    }
    const next = Math.min(idle, this.#probeBy, this.#lastIn + SILENCE_MS);
    this.#timer = setTimeout(() => {
      const current = performance.now();
      if (this.#expired(current)) return;
      this.#schedule(current);
    }, next - now);
  }

  readonly #abort = (): void => this.#finish(new RelayError("closed"));

  #finish(failure: RelayError): void {
    if (this.#failure) return;
    this.#failure = failure;
    clearTimeout(this.#timer);
    clearTimeout(this.#drainTimer);
    this.#signal.removeEventListener("abort", this.#abort);
    const socket = this.#socket;
    socket.onopen = socket.onmessage = socket.onclose = null;
    socket.close();
    this.#queue.length = 0;
    this.#open.reject(failure);
    this.#end.resolve(failure);
    this.#read?.reject(failure);
    this.#drain?.reject(failure);
  }
}
