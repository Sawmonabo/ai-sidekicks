import { DeviceChannel } from "./channel.js";
import { ChannelError, type Bytes } from "./cipher.js";
import type { ChannelFrame } from "./frame.js";
import type { ChannelLinks } from "./handshake.js";
import type { DeviceEndpoint, MessagePipe } from "./pipe.js";

interface Receiver {
  ready(links: ChannelLinks): void;
  receive(frame: ChannelFrame): Promise<void>;
  lost(error: ChannelError): void;
}

interface Write {
  frame: ChannelFrame;
  receipt: PromiseWithResolvers<void>;
}

/** Keep one authenticated session and one renewal clock per carrier. The application
 * owns the single outgoing frame even when the other carrier is also ready. */
export class Carrier {
  readonly #pipe: MessagePipe;
  readonly #channel: DeviceChannel;
  readonly #receiver: Receiver;
  #closed = false;
  #ready = false;
  #wake = Promise.withResolvers<void>();
  #timer: ReturnType<typeof setTimeout> | undefined;
  #input: Bytes | undefined;
  #output: Write | undefined;
  #reading = false;

  constructor(
    pipe: MessagePipe,
    endpoint: Pick<DeviceEndpoint, "links" | "key" | "current">,
    receiver: Receiver,
  ) {
    this.#pipe = pipe;
    this.#receiver = receiver;
    const { channel, message } = DeviceChannel.offer(
      endpoint.links,
      endpoint.key,
      (links) => !this.#closed && endpoint.current(links),
    );
    this.#channel = channel;
    void pipe.closed.then(this.#lost, this.#lost);
    void this.#drive(message).catch(this.#lost);
  }

  get ready(): boolean {
    return !this.#closed && this.#ready;
  }

  authorized(): ChannelLinks {
    return this.#channel.authorized();
  }

  async send(frame: ChannelFrame): Promise<void> {
    if (!this.ready || this.#output) throw new ChannelError();
    const receipt = Promise.withResolvers<void>();
    this.#output = { frame, receipt };
    this.#wake.resolve();
    return receipt.promise;
  }

  close(): void {
    if (this.#closed) return;
    this.#closed = true;
    clearTimeout(this.#timer);
    this.#channel.close();
    this.#pipe.close();
    this.#wake.resolve();
    this.#output?.receipt.reject(new ChannelError());
  }

  readonly #lost = (error: unknown): void => {
    if (this.#closed) return;
    this.close();
    this.#receiver.lost(error instanceof ChannelError ? error : new ChannelError());
  };

  #arm(): void {
    clearTimeout(this.#timer);
    const now = performance.now();
    const channel = this.#channel;
    const at = now < channel.deadline ? channel.deadline : channel.expires;
    this.#timer = setTimeout(
      () => {
        if (performance.now() >= channel.expires) {
          this.#lost(new ChannelError());
          return;
        }
        this.#wake.resolve();
        this.#arm();
      },
      Math.max(0, at - now),
    );
  }

  async #write(bytes: Bytes): Promise<void> {
    this.#channel.authorized();
    await this.#pipe.send(bytes);
  }

  async #drive(message: Bytes): Promise<void> {
    const channel = this.#channel;
    this.#arm();
    await this.#write(message);
    let sentLast = true;
    while (!this.#closed) {
      if (performance.now() >= channel.deadline) {
        const request = await channel.onDeadline();
        if (request) await this.#write(request);
        continue;
      }
      if (!this.#reading) {
        this.#reading = true;
        void this.#pipe.receive().then((bytes) => {
          this.#input = bytes;
          this.#wake.resolve();
        }, this.#lost);
      }
      const output = this.#output;
      if (this.#input && (sentLast || !output || !channel.writable)) {
        const result = await channel.receive(this.#input);
        this.#input = undefined;
        this.#reading = false;
        sentLast = false;
        if (this.#closed) return;
        const links = channel.authorized();
        switch (result.kind) {
          case "send":
            await this.#write(result.message);
            break;
          case "ready":
            this.#arm();
            if (!this.#ready) {
              this.#ready = true;
              this.#receiver.ready(links);
            }
            break;
          case "message":
            await this.#receiver.receive(result.frame);
            break;
        }
      } else if (output && channel.writable) {
        await this.#write(await channel.send(output.frame));
        this.#output = undefined;
        output.receipt.resolve();
        sentLast = true;
      } else {
        await this.#wake.promise;
        this.#wake = Promise.withResolvers<void>();
      }
    }
  }
}
