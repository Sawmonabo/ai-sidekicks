import { randomUUID } from "node:crypto";
import { MessageChannelMain, type WebContents } from "electron";
import type { RendererWindow } from "./factory.js";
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

/** Only re-enable windows that were accepting edits before this handoff. */
export function pauseEditing(windows: readonly VisibleWindow[]): () => void {
  const enabled = windows
    .map(({ rendererWindow }) => rendererWindow.baseWindow)
    .filter((window) => !window.isDestroyed() && window.isEnabled());
  for (const window of enabled) window.setEnabled(false);
  return () => {
    for (const window of enabled) if (!window.isDestroyed()) window.setEnabled(true);
  };
}

/** The window set stays closed to new editors until handoff or the caller's release. */
export class WindowHandoff {
  #held: string | undefined;

  /** Opening an editable window after the save would bypass the close decision. */
  public get held(): boolean {
    return this.#held !== undefined;
  }

  /** Wait for answers without a timeout. Freeze only the final, bounded save, on the original document. */
  public async prepare(
    windows: readonly VisibleWindow[],
    current: () => WebContents | undefined,
    signal: AbortSignal,
    forUpdate: boolean,
    waitMs: number,
    carry: () => Promise<void>,
  ): Promise<() => void> {
    signal.throwIfAborted();
    const document = current();
    const id = randomUUID();
    if (document && !document.isDestroyed())
      await saveDocument(document, { prepareClose: id }, signal);
    signal.throwIfAborted();
    if (document && document.isDestroyed()) throw new Error("The desktop closed before saving.");
    const before = new Set(windows);
    if (this.#held) throw new Error("Another save is in progress.");
    this.#held = id;
    let enable: (() => void) | undefined;
    const resume = (): void => {
      if (this.#held !== id) return;
      this.#held = undefined;
      enable?.();
    };
    const saving = AbortSignal.any([signal, AbortSignal.timeout(waitMs)]);
    const interrupted = Promise.withResolvers<never>();
    const stop = (): void => interrupted.reject(new Error("Saving was interrupted."));
    saving.addEventListener("abort", stop, { once: true });
    try {
      enable = pauseEditing(windows);
      await Promise.race([
        interrupted.promise,
        Promise.all([
          carry(),
          document ? saveDocument(document, { finishClose: id, forUpdate }, saving) : undefined,
        ]),
      ]);
      saving.throwIfAborted();
      if (document !== current() || windows.some((window) => !before.has(window)))
        throw new Error("The desktop changed while saving.");
      return resume;
    } catch (error) {
      resume();
      throw error;
    } finally {
      saving.removeEventListener("abort", stop);
    }
  }
}

interface VisibleWindow {
  readonly rendererWindow: RendererWindow;
}
