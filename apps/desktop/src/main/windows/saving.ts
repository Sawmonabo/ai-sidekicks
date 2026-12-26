import { MessageChannelMain, type WebContents } from "electron";
import { WINDOW_ACTION_CHANNEL } from "#shared/bridge-channels.js";
import type { WindowSaveAction } from "#shared/preload-api.js";

/** Wait for the shared renderer's own acknowledgment of all window and draft writes. */
export async function saveDocument(
  document: WebContents,
  action: WindowSaveAction,
  signal?: AbortSignal,
): Promise<void> {
  signal?.throwIfAborted();
  const { port1, port2 } = new MessageChannelMain();
  const { promise, resolve, reject } = Promise.withResolvers<void>();
  const cancel = (): void => reject(new Error("Saving was interrupted."));
  try {
    signal?.addEventListener("abort", cancel, { once: true });
    port1.once("message", (event) => {
      if (event.data === true) resolve();
      else reject(new Error("The desktop could not finish saving."));
    });
    port1.once("close", () => reject(new Error("The desktop closed before saving.")));
    port1.start();
    try {
      document.postMessage(WINDOW_ACTION_CHANNEL, action, [port2]);
    } catch (error) {
      reject(error);
      port2.close();
    }
    await promise;
  } finally {
    signal?.removeEventListener("abort", cancel);
    port1.close();
  }
}
