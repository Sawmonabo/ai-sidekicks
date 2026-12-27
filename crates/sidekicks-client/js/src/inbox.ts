import { CHANNEL_MESSAGE_BYTES } from "@ai-sidekicks/contracts/channel";

import { ChannelError, type Bytes } from "./cipher.js";

// Neither browser carrier can pause inbound delivery. Allow small frames to burst
// within the same eight-message byte budget as the relay.
const MAX_BYTES = 8 * CHANNEL_MESSAGE_BYTES;
const MAX_FRAMES = 512;

/** One consumer. Reject the entire connection if an ordered message cannot be kept. */
export class Inbox {
  readonly #messages: Bytes[] = [];
  #queued = 0;
  #pending: PromiseWithResolvers<Bytes> | undefined;
  #failure: ChannelError | undefined;

  push(data: unknown): boolean {
    if (
      this.#failure ||
      !(data instanceof ArrayBuffer) ||
      !data.byteLength ||
      data.byteLength > CHANNEL_MESSAGE_BYTES
    )
      return false;
    if (this.#pending) {
      this.#pending.resolve(new Uint8Array(data));
      this.#pending = undefined;
    } else {
      if (this.#messages.length >= MAX_FRAMES || this.#queued + data.byteLength > MAX_BYTES)
        return false;
      this.#messages.push(new Uint8Array(data));
      this.#queued += data.byteLength;
    }
    return true;
  }

  async receive(): Promise<Bytes> {
    if (this.#failure) throw this.#failure;
    if (this.#pending) throw new ChannelError();
    const message = this.#messages.shift();
    if (message) {
      this.#queued -= message.byteLength;
      return message;
    }
    this.#pending = Promise.withResolvers<Bytes>();
    return this.#pending.promise;
  }

  close(error: ChannelError): void {
    this.#failure = error;
    this.#messages.length = 0;
    this.#pending?.reject(error);
    this.#pending = undefined;
  }
}
