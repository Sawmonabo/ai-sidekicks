import type { SubscriptionId } from "@ai-sidekicks/contracts/jsonrpc/streaming";

import { ChannelError } from "../cipher.js";
import type { DeviceConnection } from "../pipe.js";
import { DataChannel } from "./data-channel.js";

/** An authenticated device always offers. One ICE subscription owns the answer and
 * candidate exchange. A network change restarts ICE on the same live data channel. */
export class DirectPeer {
  readonly #open: (pipe: DataChannel) => void;
  #stun: string | undefined;
  #peer: RTCPeerConnection | undefined;
  #data: DataChannel | undefined;
  #connection: DeviceConnection | undefined;
  #generation: AbortController | undefined;
  #restarts = 0;
  #opening = false;

  constructor(open: (pipe: DataChannel) => void) {
    this.#open = open;
  }

  /** Initial offer, or re-open a channel on the retained RTC after an unplanned loss. */
  connect(connection: DeviceConnection, stun: string): void {
    this.#generation?.abort();
    if (stun !== this.#stun) this.discard();
    this.#stun = stun;
    this.#connection = connection;
    this.#opening = false;
    this.#restarts = 0;
    this.restart();
  }

  restart(): void {
    if (!this.#connection) return;
    this.#restarts += 1;
    this.#start();
  }

  /** Keep the setup subscription on the relay for the machine's next restart request. */
  discard(): void {
    this.#opening = false;
    this.#closeData();
    const peer = this.#peer;
    this.#peer = undefined;
    if (peer) {
      peer.onconnectionstatechange = peer.oniceconnectionstatechange = peer.onicecandidate = null;
      peer.close();
    }
  }

  close(): void {
    this.#generation?.abort();
    this.#generation = undefined;
    this.#connection = undefined;
    this.#restarts = 0;
    this.discard();
  }

  #closeData(): void {
    this.#data?.close();
    this.#data = undefined;
  }

  #start(): void {
    const connection = this.#connection;
    if (!connection || this.#opening || !this.#restarts) return;
    this.#restarts -= 1;
    this.#opening = true;
    this.#generation?.abort();
    const generation = new AbortController();
    this.#generation = generation;
    void this.#negotiate(connection, generation.signal).catch(() =>
      this.#failed(generation.signal),
    );
  }

  #failed(signal: AbortSignal): void {
    if (signal.aborted) return;
    this.#generation?.abort();
    this.#opening = false;
    // A failed route update alone cannot retire an established data channel.
    if (!this.#data?.open) this.discard();
    this.#start();
  }

  #localPeer(): RTCPeerConnection {
    if (this.#peer) {
      this.#peer.restartIce();
      return this.#peer;
    }
    const peer = new RTCPeerConnection({
      iceServers: [{ urls: "stun:" + this.#stun }],
    });
    this.#peer = peer;
    peer.oniceconnectionstatechange = peer.onconnectionstatechange = () => {
      if (this.#peer !== peer) return;
      const state = peer.connectionState;
      if (state === "failed" || state === "closed") this.discard();
      else if (
        state === "disconnected" ||
        peer.iceConnectionState === "disconnected" ||
        peer.iceConnectionState === "failed"
      )
        this.#closeData();
    };
    return peer;
  }

  async #negotiate(connection: DeviceConnection, signal: AbortSignal): Promise<void> {
    const peer = this.#localPeer();
    if (!this.#data) {
      const pipe = new DataChannel(
        peer.createDataChannel("sidekicks", { ordered: true }),
        (opened) => {
          if (this.#data === opened) this.#open(opened);
          else opened.close();
        },
      );
      this.#data = pipe;
      void pipe.closed.then(() => {
        if (this.#data === pipe) this.#data = undefined;
      });
    }
    const description = await peer.createOffer();
    signal.throwIfAborted();
    await peer.setLocalDescription(description);
    signal.throwIfAborted();
    const local = peer.localDescription;
    if (!local?.sdp) throw new ChannelError();
    const offer = local.sdp
      .split(/\r?\n/)
      .filter((line) => !line.startsWith("a=candidate:") && line !== "a=end-of-candidates")
      .join("\r\n");
    const publisher = new Publisher(connection, signal, () => this.#failed(signal));
    const username = /^a=ice-ufrag:(\S+)/m.exec(local.sdp)?.[1];
    peer.onicecandidate = ({ candidate }) => {
      if (
        candidate?.candidate &&
        (!candidate.usernameFragment || candidate.usernameFragment === username)
      )
        publisher.add(candidate.candidate);
    };
    // Sockets kept on an ICE restart may already have candidates at setLocalDescription.
    for (const line of local.sdp.split(/\r?\n/)) {
      if (line.startsWith("a=candidate:")) publisher.add(line.slice(2));
    }
    const state = await connection.subscribeDirect({ offer }, signal);
    signal.throwIfAborted();
    publisher.open(state.subscriptionId);

    let answered = false;
    let previous = new Set<string>();
    for await (const remote of state.values) {
      signal.throwIfAborted();
      if (this.#peer !== peer) {
        if (remote.restartRequests > 0) this.restart();
        continue;
      }
      if (!answered) {
        await peer.setRemoteDescription({ type: "answer", sdp: remote.answer });
        signal.throwIfAborted();
        answered = true;
      }
      for (const candidate of remote.candidates) {
        if (previous.has(candidate)) continue;
        await peer.addIceCandidate({ candidate, sdpMLineIndex: 0 });
        signal.throwIfAborted();
      }
      previous = new Set(remote.candidates);
      // A new offer replaces this subscription, covering every request in this reading.
      this.#opening = false;
      if (remote.restartRequests > 0) this.#restarts = Math.max(1, this.#restarts);
      this.#start();
      if (signal.aborted) return;
    }
    if (!signal.aborted) throw new ChannelError();
  }
}

/** One ICE generation's local candidates. Keep only distinct lines and publish them in
 * gathering order after the offer is acknowledged. At most one candidate call is pending. */
class Publisher {
  readonly #connection: DeviceConnection;
  readonly #signal: AbortSignal;
  readonly #failed: () => void;
  readonly #candidates = new Set<string>();
  readonly #unsent = this.#candidates.values();
  #subscription: SubscriptionId | undefined;
  #sending = false;
  #sent = 0;

  constructor(connection: DeviceConnection, signal: AbortSignal, failed: () => void) {
    this.#connection = connection;
    this.#signal = signal;
    this.#failed = failed;
  }

  add(candidate: string): void {
    if (this.#signal.aborted || this.#candidates.has(candidate)) return;
    this.#candidates.add(candidate);
    this.#start();
  }

  open(subscription: SubscriptionId): void {
    this.#subscription = subscription;
    this.#start();
  }

  #start(): void {
    if (this.#sending || !this.#subscription || this.#signal.aborted) return;
    this.#sending = true;
    void this.#publish(this.#subscription).catch(this.#failed);
  }

  async #publish(subscriptionId: SubscriptionId): Promise<void> {
    while (!this.#signal.aborted && this.#sent < this.#candidates.size) {
      const next = this.#unsent.next();
      if (next.done) throw new ChannelError();
      await this.#connection.addCandidate({ subscriptionId, candidate: next.value }, this.#signal);
      this.#sent++;
    }
    this.#sending = false;
  }
}
