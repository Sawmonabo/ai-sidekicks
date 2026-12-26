import { WindowActionSignal } from "#shared/bridge-channels.js";
import type { WindowAction, WindowSaveAction } from "#shared/preload-api.js";

/** Commands that do not need the current renderer's save acknowledgment. */
export type WindowCommand = Exclude<WindowAction, WindowSaveAction>;

/** Keep each explicit New window request until the active console can open its picker. */
export class WindowActions {
  readonly #send: (command: WindowCommand) => boolean;
  #ready = false;
  #layoutReady = false;
  #pendingNewWindows = 0;

  /** The registry withholds the document during replacement, recovery and quit. */
  public constructor(send: (command: WindowCommand) => boolean) {
    this.#send = send;
  }

  /** The current renderer can answer a save or a native pane close. */
  public get ready(): boolean {
    return this.#ready;
  }

  /** An opening link must arrive before a waiting picker becomes current. */
  public get hasPendingNewWindow(): boolean {
    return this.#pendingNewWindows > 0;
  }

  /** A replacement document must install its own handler and settle its own layout. */
  public reset(): void {
    this.#ready = false;
    this.#layoutReady = false;
  }

  /** A live handler can answer saves and close requests before layout restoration finishes. */
  public setReady(signal: WindowActionSignal): void {
    if (signal === WindowActionSignal.LayoutReady) this.#layoutReady = true;
    else this.#ready = signal === WindowActionSignal.Subscribed;
    this.deliver();
  }

  /** A close or pane return targets a live window. Only New can survive a document change. */
  public deliver(action?: WindowCommand): void {
    if (action && action !== "new") {
      if (this.#ready) this.#send(action);
      return;
    }
    if (action === "new") this.#pendingNewWindows += 1;
    if (!this.#ready || !this.#layoutReady) return;
    while (this.hasPendingNewWindow) {
      if (!this.#send("new")) return;
      this.#pendingNewWindows -= 1;
    }
  }
}
