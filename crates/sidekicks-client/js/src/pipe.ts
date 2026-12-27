import type {
  ChannelDirectPathCandidateAddRequest,
  ChannelDirectPathState,
  ChannelDirectPathSubscribeRequest,
} from "@ai-sidekicks/contracts/channel/direct-path";
import type { SubscribeAcknowledgmentResponse } from "@ai-sidekicks/contracts/jsonrpc/streaming";

import { Carrier } from "./carrier.js";
import { DeviceChannel } from "./channel.js";
import { ChannelError, type Bytes } from "./cipher.js";
import { Hold } from "./direct/hold.js";
import { DirectPeer } from "./direct/peer.js";
import type { ChannelFrame } from "./frame.js";
import type { ChannelLinks, DeviceKey } from "./handshake.js";
import { RelayError, type RelaySocket } from "./relay/websocket.js";

export { ChannelError, type Bytes } from "./cipher.js";
export type { ChannelFrame } from "./frame.js";
export type { ChannelLinks, DeviceKey } from "./handshake.js";

/** One reliable ordered carrier of whole messages. Closing releases all pending operations. */
export interface MessagePipe {
  readonly closed: Promise<ChannelError>;
  send(message: Bytes): Promise<void>;
  receive(): Promise<Bytes>;
  close(): void;
}

export type LaneFrame = Exclude<ChannelFrame, { kind: "cutOver" }>;

/** One initialized or initializing RPC connection. Signaling uses its ordinary typed
 * methods after initialization and cancels the subscription when its signal ends. */
export interface DeviceConnection {
  receive(frame: LaneFrame, signal: AbortSignal): Promise<void>;
  next(signal: AbortSignal): Promise<LaneFrame>;
  /** Control plus admitted and opening lane windows, subject to the connection limit. */
  receiveWindows(): number;
  subscribeDirect(
    request: ChannelDirectPathSubscribeRequest,
    signal: AbortSignal,
  ): Promise<SubscribeAcknowledgmentResponse & { values: AsyncIterable<ChannelDirectPathState> }>;
  addCandidate(request: ChannelDirectPathCandidateAddRequest, signal: AbortSignal): Promise<void>;
}

/** The owner supplies verified links, aborts on withdrawal and owns reconnect policy. */
export interface DeviceEndpoint {
  links: ChannelLinks;
  key: DeviceKey;
  current(links: ChannelLinks): boolean;
  /** Begin initialization and stream recovery. Aborting ends all work for this connection. */
  open(links: ChannelLinks, signal: AbortSignal): DeviceConnection;
  /** Restore the backup while the direct path is healthy. Reject on terminal loss of access. */
  reconnectRelay(error: ChannelError, signal: AbortSignal): Promise<RelaySocket>;
  subscribeNetworkChange?(listener: () => void): () => void;
}

/** A successful cut-over keeps the same connection. A loss after cut-over starts a fresh
 * connection over the retained authenticated relay. Other losses reject for owner recovery. */
export async function runDeviceChannel(
  pipe: RelaySocket,
  endpoint: DeviceEndpoint,
  signal: AbortSignal,
): Promise<void> {
  const handover = new Handover(endpoint);
  const close = (): void => handover.close();
  try {
    if (signal.aborted) return;
    signal.addEventListener("abort", close, { once: true });
    await handover.run(pipe);
  } finally {
    signal.removeEventListener("abort", close);
    handover.close();
    pipe.close();
  }
}

interface Connection {
  controller: AbortController;
  rpc: DeviceConnection;
  phase: "relay" | "holding" | "direct";
  hold: Hold | undefined;
  writing?: Promise<void>;
  marker?: Promise<void>;
  draining?: Promise<void>;
}

class Handover {
  readonly #endpoint: DeviceEndpoint;
  readonly #identity: Pick<DeviceEndpoint, "links" | "key" | "current">;
  readonly #peer = new DirectPeer((pipe) => this.#attachDirect(pipe));
  readonly #stop = new AbortController();
  readonly #done = Promise.withResolvers<void>();
  #relay: Carrier | undefined;
  #socket: RelaySocket | undefined;
  #direct: Carrier | undefined;
  #connection: Connection | undefined;
  #unsubscribe: (() => void) | undefined;

  constructor(endpoint: DeviceEndpoint) {
    this.#endpoint = endpoint;
    this.#identity = {
      links: DeviceChannel.pin(endpoint.links),
      key: endpoint.key,
      current: (links) => endpoint.current(links),
    };
  }

  run(pipe: RelaySocket): Promise<void> {
    this.#attachRelay(pipe);
    if (this.#stop.signal.aborted) return this.#done.promise;
    this.#unsubscribe = this.#endpoint.subscribeNetworkChange?.(() => {
      this.#socket?.probe();
      this.#peer.restart();
    });
    return this.#done.promise;
  }

  close(): void {
    if (this.#stop.signal.aborted) return;
    this.#stop.abort();
    this.#connection?.controller.abort();
    this.#direct?.close();
    this.#relay?.close();
    this.#peer.close();
    this.#unsubscribe?.();
    this.#done.resolve();
  }

  #fail(error: unknown): void {
    this.#done.reject(error instanceof ChannelError ? error : new ChannelError());
    this.close();
  }

  #attachRelay(pipe: RelaySocket): void {
    if (this.#stop.signal.aborted) {
      pipe.close();
      return;
    }
    this.#socket = pipe;
    try {
      this.#relay = new Carrier(pipe, this.#identity, {
        ready: (links) => {
          // A restored backup must never reinitialize the direct connection.
          if (!this.#connection) this.#open(links, pipe.stunAddress);
        },
        receive: (frame) => this.#fromRelay(frame),
        lost: (error) => {
          this.#relay = undefined;
          this.#socket = undefined;
          if (
            this.#connection?.phase !== "direct" ||
            error.refusal ||
            (error instanceof RelayError && error.reason === "displaced")
          ) {
            this.#fail(error);
            return;
          }
          void this.#replaceRelay(error).catch((failure: unknown) => this.#fail(failure));
        },
      });
    } catch (error) {
      pipe.close();
      this.#fail(error);
    }
  }

  async #replaceRelay(error: ChannelError): Promise<void> {
    const socket = await this.#endpoint.reconnectRelay(error, this.#stop.signal);
    this.#attachRelay(socket);
  }

  #open(links: ChannelLinks, stun: string): void {
    this.#connection?.controller.abort();
    if (this.#stop.signal.aborted) return;
    const controller = new AbortController();
    const connection: Connection = {
      controller,
      rpc: this.#endpoint.open(links, controller.signal),
      phase: "relay",
      hold: new Hold(),
    };
    if (this.#stop.signal.aborted) {
      controller.abort();
      return;
    }
    this.#connection = connection;
    void this.#write(connection).catch((error: unknown) => {
      if (!controller.signal.aborted) this.#fail(error);
    });
    this.#peer.connect(connection.rpc, stun);
  }

  #attachDirect(pipe: MessagePipe): void {
    const connection = this.#connection;
    if (this.#stop.signal.aborted || !connection || this.#direct) {
      pipe.close();
      return;
    }
    try {
      const direct: Carrier = new Carrier(pipe, this.#identity, {
        ready: () => {
          const marker = this.#switch(connection, direct);
          connection.marker = marker;
          void marker.then(
            () => {
              if (connection.marker === marker) delete connection.marker;
            },
            (error: unknown) => this.#fail(error),
          );
        },
        receive: (frame) => this.#fromDirect(connection, frame),
        lost: (error) => {
          this.#direct = undefined;
          this.#directLost(connection, error);
        },
      });
      this.#direct = direct;
    } catch (error) {
      pipe.close();
      this.#fail(error);
    }
  }

  #directLost(connection: Connection, error: ChannelError): void {
    if (connection.phase === "relay") {
      this.#peer.discard();
      return;
    }
    // A previous reply may still arrive while the marker is in flight.
    if (connection.phase === "holding" || !this.#relay?.ready || !this.#socket) {
      this.#fail(error);
      return;
    }
    try {
      this.#open(this.#relay.authorized(), this.#socket.stunAddress);
    } catch (failure) {
      this.#fail(failure);
    }
  }

  async #switch(connection: Connection, direct: Carrier): Promise<void> {
    // Complete any preceding relay write. A pending RPC read follows this marker.
    await connection.writing;
    if (direct !== this.#direct || connection.controller.signal.aborted) return;
    const relay = this.#relay;
    if (!relay) throw new ChannelError();
    connection.phase = "holding";
    await relay.send({ kind: "cutOver" });
  }

  async #write(connection: Connection): Promise<void> {
    const signal = connection.controller.signal;
    while (!signal.aborted) {
      const frame = await connection.rpc.next(signal);
      while (connection.marker) await connection.marker;
      if (signal.aborted) return;
      const carrier = connection.phase === "relay" ? this.#relay : this.#direct;
      if (!carrier) throw new ChannelError();
      connection.hold?.sent(frame);
      connection.writing = carrier.send(frame);
      await connection.writing;
    }
  }

  async #fromRelay(frame: ChannelFrame): Promise<void> {
    const connection = this.#connection;
    const hold = connection?.hold;
    if (!connection || !hold) {
      this.#fail(new ChannelError());
      return;
    }
    const signal = connection.controller.signal;
    if (frame.kind !== "cutOver") {
      hold.received(frame);
      await connection.rpc.receive(frame, signal);
      return;
    }
    if (connection.phase !== "holding" || !this.#direct?.ready) throw new ChannelError();
    connection.phase = "direct";
    connection.hold = undefined;
    // Leave the direct reader at its next message until the held prefix is consumed.
    connection.draining = drain(connection, hold);
    try {
      await connection.draining;
    } catch (error) {
      if (!signal.aborted) this.#fail(error);
    }
  }

  async #fromDirect(connection: Connection, frame: ChannelFrame): Promise<void> {
    if (frame.kind === "cutOver" || connection.phase === "relay") throw new ChannelError();
    const signal = connection.controller.signal;
    try {
      if (connection.hold) {
        connection.hold.push(frame, connection.rpc.receiveWindows());
        return;
      }
      await connection.draining;
      if (!signal.aborted) await connection.rpc.receive(frame, signal);
    } catch (error) {
      if (!signal.aborted) this.#fail(error);
    }
  }
}

async function drain(connection: Connection, hold: Hold): Promise<void> {
  const signal = connection.controller.signal;
  for (const frame of hold.drain()) {
    if (signal.aborted) return;
    await connection.rpc.receive(frame, signal);
  }
}
