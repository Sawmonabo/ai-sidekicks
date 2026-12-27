import type { VoiceCallFrame } from "@ai-sidekicks/contracts/voice";
import { VOICE_CALL_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import { isWireRecord } from "#renderer/lib/wire/record.js";
import type { ScheduledHandle } from "#renderer/lib/clock.js";
import { answerLost, callDaemon } from "../../daemon/reply.js";
import { openObservedSubscription } from "../../transport/observed-subscription.js";
import { startFailure, type RecordingTarget, type VoiceFailure } from "../recording.js";

/** The audio track is always the worklet's destination. Only the daemon sees the account. */
export class CallPeer {
  readonly #target: RecordingTarget;
  readonly #output: MediaStreamAudioDestinationNode;
  readonly #events: PeerEvents;
  readonly #speaker = new Audio();
  #peer: RTCPeerConnection | undefined;
  #timeout: ScheduledHandle | undefined;
  #release: Unsubscribe | undefined;
  #operation: Promise<string | undefined> | undefined;
  #connected = false;
  #retried = false;
  #disposed = false;
  #interim = "";

  constructor(
    target: RecordingTarget,
    output: MediaStreamAudioDestinationNode,
    events: PeerEvents,
  ) {
    this.#target = target;
    this.#output = output;
    this.#events = events;
  }

  async connect(): Promise<void> {
    if (this.#disposed) return;
    const { bridge, sessionId, clock } = this.#target;
    let peer: RTCPeerConnection | undefined;
    try {
      const current = new RTCPeerConnection();
      peer = current;
      this.#peer = current;
      for (const track of this.#output.stream.getAudioTracks())
        current.addTrack(track, this.#output.stream);
      current.ontrack = (event) => {
        if (this.#peer !== current) return;
        this.#speaker.srcObject = new MediaStream([event.track]);
        void this.#speaker.play().catch(() => {
          if (this.#peer === current) this.#failed();
        });
      };
      current.onconnectionstatechange = () => {
        if (this.#peer !== current) return;
        switch (current.connectionState) {
          case "connected":
            this.#clearTimeout();
            if (!this.#connected) {
              this.#connected = true;
              this.#events.connected();
            }
            break;
          case "closed":
          case "failed":
          case "disconnected":
            this.#failed();
            break;
        }
      };
      const channel = current.createDataChannel("oai-events");
      channel.onmessage = (event) => {
        if (this.#peer === current && this.#speaker.muted && startsAnswer(event.data))
          this.#speaker.muted = false;
      };
      const offer = await current.createOffer();
      if (this.#peer !== current) return;
      await current.setLocalDescription(offer);
      if (this.#peer !== current) return;
      const offerSdp = current.localDescription?.sdp ?? offer.sdp;
      if (!offerSdp) {
        this.#failed();
        return;
      }
      const operationId = crypto.randomUUID();
      const opening = callDaemon(bridge, "voice.call.start", {
        binding: this.#target.binding,
        operationId,
        sessionId,
        offerSdp,
      });
      // An explicit end while the offer is pending owns the late stop too.
      // Keep only the operation ID once the answer arrives.
      this.#operation = opening.then((answer) =>
        answer.status === "served" || answerLost(answer) ? operationId : undefined,
      );
      const reply = await opening;
      if (this.#peer !== current) return;
      if (reply.status === "refused") {
        const { code } = reply.refusal;
        this.#failed(
          startFailure(code, "call"),
          code === "provider.timeout" || code === "voice.call.startFailed",
        );
        return;
      }
      const release = openObservedSubscription(bridge.transportReconnect, () =>
        bridge.daemon.subscribe(
          VOICE_CALL_STREAM,
          { operationId },
          (payload) => {
            if (this.#peer === current) this.#receive(payload as VoiceCallFrame);
          },
          () => {
            if (this.#peer === current) this.#failed(undefined, false);
          },
        ),
      );
      if (this.#peer !== current) {
        release();
        return;
      }
      this.#release = release;
      this.#timeout = clock.scheduleTimeout(() => this.#failed(), 15_000);
      await current.setRemoteDescription({ type: "answer", sdp: reply.value.answerSdp });
    } catch {
      if (this.#peer === peer) this.#failed();
    }
  }

  silence(): void {
    this.#speaker.muted = true;
  }

  dispose(): Promise<boolean> | undefined {
    if (this.#disposed) return undefined;
    this.#disposed = true;
    return this.#closePeer();
  }

  #receive(frame: VoiceCallFrame): void {
    if (frame.sessionId !== this.#target.sessionId) return;
    switch (frame.kind) {
      case "userTranscriptDelta":
        this.#interim += frame.delta;
        this.#target.onWords("", this.#interim);
        break;
      case "userTranscriptDone":
        this.#interim = "";
        this.#target.onWords("", "");
        break;
      case "ended":
        this.#operation = undefined;
        if (frame.cause === "stopped") this.#events.ended();
        else
          this.#failed(undefined, frame.cause === "closed" && frame.reason === "transport_closed");
        break;
    }
  }

  #failed(failure: VoiceFailure = { reason: "notSent" }, retry = true): void {
    if (this.#disposed) return;
    // A fresh offer is needed even when the first start failed before returning an answer.
    if (retry && !this.#connected && !this.#retried && failure.reason === "notSent") {
      this.#retried = true;
      void this.#closePeer();
      void this.connect();
    } else this.#events.ended(failure);
  }

  #clearTimeout(): void {
    if (this.#timeout !== undefined) this.#target.clock.cancel(this.#timeout);
    this.#timeout = undefined;
  }

  #closePeer(): Promise<boolean> | undefined {
    this.#clearTimeout();
    const peer = this.#peer;
    this.#peer = undefined;
    this.#release?.();
    this.#release = undefined;
    this.#speaker.pause();
    this.#speaker.srcObject = null;
    peer?.close();
    const operation = this.#operation;
    this.#operation = undefined;
    const { bridge } = this.#target;
    return operation?.then(async (operationId) => {
      if (!operationId) return true;
      const answer = await callDaemon(bridge, "voice.call.stop", { operationId });
      return answer.status === "served";
    });
  }
}

interface PeerEvents {
  connected(): void;
  ended(failure?: VoiceFailure): void;
}

function startsAnswer(data: unknown): boolean {
  if (typeof data !== "string") return false;
  let event: unknown;
  try {
    event = JSON.parse(data);
  } catch {
    // Unknown data channel messages cannot unmute a silenced answer.
    return false;
  }
  if (!isWireRecord(event) || event["type"] !== "turn.created") return false;
  const turn = event["turn"];
  return (isWireRecord(turn) ? turn["role"] : event["role"]) === "assistant";
}
