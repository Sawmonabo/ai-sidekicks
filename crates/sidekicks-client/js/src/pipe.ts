import { DeviceChannel } from "./channel.js";
import { ChannelError, type Bytes } from "./cipher.js";
import type { ChannelFrame } from "./frame.js";
import type { ChannelLinks, DeviceKey } from "./handshake.js";

export { ChannelError, type Bytes } from "./cipher.js";
export type { ChannelFrame } from "./frame.js";
export type { ChannelLinks, DeviceKey } from "./handshake.js";

/** One reliable ordered carrier of whole messages. Close must release any pending operations. */
export interface MessagePipe {
  readonly closed: Promise<ChannelError>;
  send(message: Bytes): Promise<void>;
  receive(): Promise<Bytes>;
  close(): void;
}

/** The owner supplies the original verified links and aborts on withdrawal. The frame
 * callbacks run only after authentication. Each pending read transfers one frame to the channel. */
export interface DeviceEndpoint {
  links: ChannelLinks;
  key: DeviceKey;
  current(links: ChannelLinks): boolean;
  ready(links: ChannelLinks): void;
  receive(frame: ChannelFrame, signal: AbortSignal): Promise<void>;
  next(signal: AbortSignal): Promise<ChannelFrame>;
}

/** Drive one fresh channel until aborted or lost. A failure rejects and closes the pipe.
 * Never replay a frame from a failed pipe on another connection. */
export async function runDeviceChannel(
  pipe: MessagePipe,
  endpoint: DeviceEndpoint,
  signal: AbortSignal,
): Promise<void> {
  const stop = new AbortController();
  const done = Promise.withResolvers<void>();
  let wake = Promise.withResolvers<void>();
  let timer: number | undefined;
  let input: Bytes | undefined;
  let output: ChannelFrame | undefined;
  let reading = false;
  let writing = false;
  let opened = false;
  let sentLast = true;

  function cancel(): void {
    done.resolve();
    stop.abort();
  }

  function fail(error: unknown): void {
    done.reject(error);
    stop.abort();
  }

  try {
    if (signal.aborted) return;
    signal.addEventListener("abort", cancel, { once: true });
    void pipe.closed.then(fail, fail);
    const { channel, message } = DeviceChannel.offer(
      endpoint.links,
      endpoint.key,
      (links) => !stop.signal.aborted && endpoint.current(links),
    );

    function arm(): void {
      clearTimeout(timer);
      const now = performance.now();
      // During a slow operation, bound the wait by the original expiry, even if the
      // scheduler cannot begin the renewal as soon as it is due.
      const at = now < channel.deadline ? channel.deadline : channel.expires;
      timer = setTimeout(
        () => {
          if (performance.now() >= channel.expires) {
            fail(new ChannelError());
            return;
          }
          wake.resolve();
          arm();
        },
        Math.max(0, at - now),
      );
    }

    function send(bytes: Bytes): Promise<void> {
      channel.authorized();
      return pipe.send(bytes);
    }

    async function drive(): Promise<void> {
      arm();
      await send(message);
      while (!stop.signal.aborted) {
        if (performance.now() >= channel.deadline) {
          const request = await channel.onDeadline();
          if (request) await send(request);
          continue;
        }

        // One pending read in each direction. Never race the same unresolved promise
        // repeatedly or queue an unbounded number of callers behind a slow writer.
        if (!reading) {
          reading = true;
          void pipe.receive().then((bytes) => {
            input = bytes;
            wake.resolve();
          }, fail);
        }
        if (channel.writable && !writing) {
          writing = true;
          channel.authorized();
          void endpoint.next(stop.signal).then((frame) => {
            output = frame;
            wake.resolve();
          }, fail);
        }

        if (input && (sentLast || !output || !channel.writable)) {
          const result = await channel.receive(input);
          input = undefined;
          reading = false;
          sentLast = false;
          if (stop.signal.aborted) return;
          const links = channel.authorized();
          switch (result.kind) {
            case "send":
              await send(result.message);
              break;
            case "ready":
              arm();
              if (!opened) endpoint.ready(links);
              opened = true;
              break;
            case "message":
              await endpoint.receive(result.frame, stop.signal);
              break;
          }
        } else if (output && channel.writable) {
          await send(await channel.send(output));
          output = undefined;
          writing = false;
          sentLast = true;
        } else {
          await wake.promise;
          wake = Promise.withResolvers<void>();
        }
      }
    }

    try {
      void drive().catch(fail);
      await done.promise;
    } finally {
      channel.close();
    }
  } finally {
    signal.removeEventListener("abort", cancel);
    clearTimeout(timer);
    stop.abort();
    wake.resolve();
    pipe.close();
  }
}
