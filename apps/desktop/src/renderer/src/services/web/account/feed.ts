import { validateDeviceListEvent, type DeviceListSnapshot } from "@ai-sidekicks/contracts/device";
import { MAX_MESSAGE_BYTES } from "@ai-sidekicks/contracts/jsonrpc/framing";
import { EventSourceParserStream } from "eventsource-parser/stream";
import { RealClock, type ScheduledHandle } from "#renderer/lib/clock.js";
import { subscribeNetworkChange } from "../channel/network.js";
import type { Access } from "./identity.js";
import { Refused, SignedOut } from "./request.js";
import { Unverified } from "./trust.js";

export interface Follower {
  snapshot(value: DeviceListSnapshot): Promise<void>;
  interrupted(cause: "offline" | "unverified"): void;
  signedOut(reason: SignedOut): Promise<void>;
}

/** A subscription starts with one complete list. Smaller events describe a
 * commit whose last event is the next complete list, including status-only changes. */
export function follow(access: Access, signal: AbortSignal, follower: Follower): () => void {
  const clock = new RealClock();
  let timer: ScheduledHandle | undefined;
  let stream: AbortController | undefined;
  let failures = 0;
  function stop() {
    if (timer !== undefined) clock.cancel(timer);
    timer = undefined;
    stream?.abort();
    stream = undefined;
  }
  function open() {
    stop();
    if (signal.aborted) return;
    stream = new AbortController();
    void read(stream);
  }
  async function read(controller: AbortController) {
    let timeout: ScheduledHandle | undefined;
    const alive = () => {
      if (timeout !== undefined) clock.cancel(timeout);
      timeout = clock.scheduleTimeout(() => controller.abort(), 45_000);
    };
    try {
      alive();
      const response = await access.request("device.subscribe", {}, controller.signal);
      if (
        !response.ok ||
        !response.body ||
        response.headers.get("Content-Type")?.split(";")[0] !== "text/event-stream"
      )
        throw new Refused(response.status);
      const events = response.body
        .pipeThrough(new TextDecoderStream("utf-8", { fatal: true }))
        .pipeThrough(
          new EventSourceParserStream({
            onError: "terminate",
            maxBufferSize: MAX_MESSAGE_BYTES,
            onComment: alive,
          }),
        );
      const reader = events.getReader();
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        alive();
        const message: unknown = JSON.parse(value.data);
        if (!validateDeviceListEvent(message)) throw new Unverified();
        if ("statementHead" in message) {
          await follower.snapshot(message);
          failures = 0;
        }
      }
      if (stream === controller) follower.interrupted("offline");
    } catch (error) {
      if (stream !== controller) return;
      if (error instanceof SignedOut) {
        await follower.signedOut(error);
        return;
      }
      follower.interrupted(error instanceof Unverified ? "unverified" : "offline");
    } finally {
      if (timeout !== undefined) clock.cancel(timeout);
      controller.abort();
    }
    if (stream === controller && !signal.aborted) {
      stream = undefined;
      timer = clock.scheduleTimeout(open, Math.min(30_000, 1000 * 2 ** Math.min(5, failures++)));
    }
  }
  const unsubscribe = subscribeNetworkChange(open);
  signal.addEventListener(
    "abort",
    () => {
      unsubscribe();
      stop();
    },
    { once: true },
  );
  open();
  return open;
}
