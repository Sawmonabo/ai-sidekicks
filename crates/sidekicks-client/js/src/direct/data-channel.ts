import { CHANNEL_MESSAGE_BYTES } from "@ai-sidekicks/contracts/channel";

import { ChannelError, type Bytes } from "../cipher.js";
import { Inbox } from "../inbox.js";
import type { MessagePipe } from "../pipe.js";

/** One ordered, reliable data channel. Pause at one buffered message until the browser
 * signals that another full message fits. No polling or timer owns this path. */
export class DataChannel implements MessagePipe {
  readonly #channel: RTCDataChannel;
  readonly #inbox = new Inbox();
  readonly #end = Promise.withResolvers<ChannelError>();
  readonly closed: Promise<ChannelError> = this.#end.promise;
  #drain: PromiseWithResolvers<void> | undefined;
  #ended = false;

  constructor(channel: RTCDataChannel, open: (pipe: DataChannel) => void) {
    this.#channel = channel;
    channel.binaryType = "arraybuffer";
    channel.bufferedAmountLowThreshold = CHANNEL_MESSAGE_BYTES;
    channel.onopen = () => open(this);
    channel.onclose = channel.onerror = () => this.close();
    channel.onmessage = (event: MessageEvent<unknown>) => {
      if (!this.#inbox.push(event.data)) this.close();
    };
    channel.onbufferedamountlow = () => {
      this.#drain?.resolve();
      this.#drain = undefined;
    };
  }

  receive(): Promise<Bytes> {
    return this.#inbox.receive();
  }

  get open(): boolean {
    return !this.#ended && this.#channel.readyState === "open";
  }

  async send(message: Bytes): Promise<void> {
    const channel = this.#channel;
    if (
      this.#ended ||
      this.#drain ||
      channel.readyState !== "open" ||
      !message.length ||
      message.length > CHANNEL_MESSAGE_BYTES
    )
      throw new ChannelError();
    channel.send(message);
    if (channel.bufferedAmount > CHANNEL_MESSAGE_BYTES) {
      this.#drain = Promise.withResolvers<void>();
      await this.#drain.promise;
    }
  }

  close(): void {
    if (this.#ended) return;
    this.#ended = true;
    const channel = this.#channel;
    channel.onopen = channel.onclose = channel.onerror = null;
    channel.onmessage = channel.onbufferedamountlow = null;
    channel.close();
    const failure = new ChannelError();
    this.#end.resolve(failure);
    this.#inbox.close(failure);
    this.#drain?.reject(failure);
  }
}
