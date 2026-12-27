import { ChannelError, type DeviceConnection } from "@ai-sidekicks/channel";
import {
  CHANNEL_DIRECT_PATH_METHOD_DESCRIPTORS,
  validateChannelDirectPathState,
  type ChannelDirectPathState,
} from "@ai-sidekicks/contracts/channel/direct-path";
import type { SubscriptionId } from "@ai-sidekicks/contracts/jsonrpc/streaming";
import type { Connection } from "./connection.js";

/** Each direct attempt is scoped to its original initialized link. A reading
 * contains all candidates and the cumulative restart count, so only the latest
 * needs to wait while the browser applies the previous answer. */
export function signalDirect(
  connection: Connection,
): Pick<DeviceConnection, "subscribeDirect" | "addCandidate"> {
  return {
    async subscribeDirect(request, signal) {
      await connection.initialized;
      signal.throwIfAborted();
      const opening = Promise.withResolvers<SubscriptionId>();
      let latest: ChannelDirectPathState | undefined;
      let wake: PromiseWithResolvers<void> | undefined;
      let ended = false;
      function end(): void {
        ended = true;
        opening.reject(new ChannelError());
        wake?.resolve();
        signal.removeEventListener("abort", close);
      }
      const cancel = connection.subscribe(
        CHANNEL_DIRECT_PATH_METHOD_DESCRIPTORS["channel.directPath.subscribe"],
        request,
        {
          opened: opening.resolve,
          deliver: (value) => {
            if (!validateChannelDirectPathState(value)) throw new ChannelError();
            latest = value;
            wake?.resolve();
          },
          end,
        },
      );
      function close(): void {
        end();
        cancel();
      }
      signal.addEventListener("abort", close, { once: true });
      async function* values(): AsyncGenerator<ChannelDirectPathState> {
        try {
          while (!ended) {
            if (latest) {
              const current = latest;
              latest = undefined;
              yield current;
            } else {
              wake = Promise.withResolvers<void>();
              await wake.promise;
              wake = undefined;
            }
          }
        } finally {
          close();
        }
      }
      return { subscriptionId: await opening.promise, values: values() };
    },
    async addCandidate(request, signal) {
      await connection.call(
        CHANNEL_DIRECT_PATH_METHOD_DESCRIPTORS["channel.directPath.candidate.add"],
        request,
        signal,
      );
    },
  };
}
