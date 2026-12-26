import type { Unsubscribe } from "#shared/preload-api.js";
import type { Clock } from "#renderer/lib/clock.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import type { BlockPaneAddress } from "#renderer/routing/panes/address.js";
import { watchPaneSubject } from "#renderer/services/daemon/session/pane-subject.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import type { RestoredReview } from "#renderer/store/window/store.js";
import type { KeptWindow } from "#renderer/store/window/layout/kept.js";

/** A saved detached pane can wait for a daemon answer without opening a native window. */
export class SavedPanes {
  readonly #pending = new Map<string, PendingPane>();
  #opened: Set<string> | undefined;
  readonly #changed: () => void;

  public constructor(changed: () => void) {
    this.#changed = changed;
  }

  public begin(): void {
    for (const pane of this.#pending.values()) pane.stop?.();
    this.#opened = new Set();
    this.#pending.clear();
  }

  /** Remember presses even while the kept window record itself is in flight. */
  public opened(sessionId: string): void {
    this.#opened?.add(sessionId);
    for (const pane of this.#pending.values()) {
      if (pane.sessionId === sessionId) this.#forget(pane);
    }
  }

  public hold(kept: readonly KeptWindow[], restored: ReadonlySet<string>): void {
    kept.forEach((item, position) => {
      if (!item.pane || item.route.kind !== "session" || restored.has(item.windowId)) return;
      const { sessionId } = item.route;
      if (this.#opened?.has(sessionId)) return;
      this.#pending.set(item.windowId, { item, sessionId, address: item.pane, position });
    });
    this.#opened = undefined;
  }

  /** A provisional console stands in for detached windows while their subjects are unknown. */
  public get isPending(): boolean {
    return this.#pending.size > 0;
  }

  public has(windowId: string): boolean {
    return this.#pending.has(windowId);
  }

  /** Writes made by other windows must retain every still unanswered address. */
  public includePending(open: KeptWindow[]): readonly KeptWindow[] {
    for (const { position, item } of this.#pending.values()) {
      if (!open.some(({ windowId }) => windowId === item.windowId)) open.splice(position, 0, item);
    }
    return open;
  }

  public watch(
    bridge: PlatformBridge,
    store: UiStateStore,
    clock: Clock,
    restore: (pane: PendingPane, review?: RestoredReview) => boolean,
  ): Unsubscribe {
    for (const pane of this.#pending.values()) {
      const retries = new ReadRetries(clock);
      let stop: Unsubscribe | undefined;
      // An unavailable native window can return later. Ask about its subject again first.
      const check = (): void => {
        stop = watchPaneSubject(
          bridge,
          store,
          clock,
          pane.sessionId,
          pane.address,
          (present, review) => {
            if (!present || restore(pane, review)) this.#forget(pane);
            else {
              review?.releaseGit?.();
              retries.noteFailed(check);
            }
          },
        );
      };
      pane.stop = () => {
        retries.cancel();
        stop?.();
      };
      check();
    }
    return () => {
      for (const pane of this.#pending.values()) pane.stop?.();
    };
  }

  #forget(pane: PendingPane): void {
    pane.stop?.();
    this.#pending.delete(pane.item.windowId);
    this.#changed();
  }
}

interface PendingPane {
  readonly item: KeptWindow;
  readonly sessionId: string;
  readonly address: BlockPaneAddress;
  readonly position: number;
  stop?: Unsubscribe;
}
