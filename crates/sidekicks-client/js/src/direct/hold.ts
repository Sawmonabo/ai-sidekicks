// Frames on the fast path can pass the relay's last writes. Leave message assembly and
// admission to the original connection, and bound only the frames waiting for the marker.
import { INITIAL_LANE_CREDIT } from "@ai-sidekicks/contracts/jsonrpc/framing";

import { ChannelError } from "../cipher.js";
import type { LaneFrame } from "../pipe.js";

interface Window {
  used: number;
  waiting: number;
  closing: boolean;
}

/** Observe both directions up to cut-over, including credits crossing the marker. */
export class Hold {
  readonly #windows = new Map<number, Window>();
  readonly #sent = new Map<number, Outstanding>();
  readonly #frames: LaneFrame[] = [];
  #controls = 0;

  sent(frame: LaneFrame): void {
    const lane = frame.lane;
    switch (frame.kind) {
      case "credit": {
        const window = this.#windows.get(lane);
        if (window) window.used = Math.max(0, window.used - frame.granted);
        break;
      }
      case "data": {
        if (frame.closesLane && frame.isEnd) {
          this.#sent.delete(lane);
          break;
        }
        const sent = this.#sent.get(lane) ?? new Outstanding();
        this.#sent.set(lane, sent);
        sent.append(frame.body.length, frame.isEnd);
        break;
      }
      case "abort": {
        const sent = this.#sent.get(lane);
        if (frame.closesLane) this.#sent.delete(lane);
        else if (sent) sent.partial = false;
        break;
      }
    }
  }

  received(frame: LaneFrame): void {
    const lane = frame.lane;
    switch (frame.kind) {
      case "credit":
        this.#sent.get(lane)?.credit(frame.granted);
        break;
      case "data": {
        const window = this.#window(lane);
        window.used += frame.body.length;
        check(window);
        window.closing ||= frame.closesLane;
        if (frame.isEnd && window.closing) this.#close(lane);
        break;
      }
      case "abort": {
        const window = this.#windows.get(lane);
        if (frame.closesLane) this.#close(lane);
        else if (window) window.closing = false;
        break;
      }
    }
  }

  push(frame: LaneFrame, windows: number): void {
    if (!Number.isSafeInteger(windows) || windows < 1) throw new ChannelError();
    if (frame.kind === "data") {
      if (!frame.body.length) throw new ChannelError();
      this.#window(0);
      const window = this.#window(frame.lane);
      window.waiting += frame.body.length;
      if (this.#windows.size > windows) throw new ChannelError();
      check(window);
    } else {
      let limit = windows;
      for (const sent of this.#sent.values()) limit += sent.count;
      if (++this.#controls > limit) throw new ChannelError();
    }
    this.#frames.push(frame);
  }

  drain(): readonly LaneFrame[] {
    return this.#frames;
  }

  #window(lane: number): Window {
    const current = this.#windows.get(lane);
    if (current) return current;
    const window = { used: 0, waiting: 0, closing: false };
    this.#windows.set(lane, window);
    return window;
  }

  #close(lane: number): void {
    if (this.#windows.get(lane)?.waiting) throw new ChannelError();
    this.#windows.delete(lane);
  }
}

class Outstanding {
  readonly #messages: number[] = [];
  partial = false;

  get count(): number {
    return this.#messages.length;
  }

  append(bytes: number, end: boolean): void {
    const last = this.#messages.length - 1;
    if (this.partial && last >= 0) this.#messages[last] = (this.#messages[last] ?? 0) + bytes;
    else this.#messages.push(bytes);
    this.partial = !end;
  }

  credit(granted: number): void {
    let count = 0;
    for (const bytes of this.#messages) {
      if (granted < bytes) {
        this.#messages[count] = bytes - granted;
        break;
      }
      granted -= bytes;
      count += 1;
    }
    this.#messages.splice(0, count);
  }
}

function check(window: Window): void {
  if (window.used + window.waiting > INITIAL_LANE_CREDIT) throw new ChannelError();
}
