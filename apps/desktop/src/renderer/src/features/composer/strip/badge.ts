import type { ChildRunCounts } from "@ai-sidekicks/contracts/orchestration";
import { Emitter } from "#renderer/lib/emitter.js";

/** The badge as drawn: absent, or its count with its accent and dimming. */
export type SidekicksBadgeReading =
  | { readonly kind: "hidden" }
  | {
      readonly kind: "shown";
      readonly count: number;
      readonly isWaiting: boolean;
      readonly isCountDimmed: boolean;
    };

/** Show live helpers while any are running, then dim the total dispatched. */
export function readSidekicksBadge(counts: ChildRunCounts | undefined): SidekicksBadgeReading {
  if (counts === undefined || counts.total === 0) {
    return { kind: "hidden" };
  }
  return {
    kind: "shown",
    count: counts.live || counts.total,
    isWaiting: counts.waiting > 0,
    isCountDimmed: counts.live === 0,
  };
}

class VisibleBadges {
  readonly #sessions = new WeakMap<Document, string>();
  readonly #changes = new Emitter<void>("Sidekicks badge visibility");

  public readonly subscribe = (notify: () => void): (() => void) => this.#changes.subscribe(notify);

  public show(owner: Document, sessionId: string): () => void {
    this.#sessions.set(owner, sessionId);
    this.#changes.emit();
    return () => {
      if (this.#sessions.get(owner) === sessionId) {
        this.#sessions.delete(owner);
        this.#changes.emit();
      }
    };
  }

  public isVisible(owner: Document | undefined, sessionId: string): boolean {
    return owner !== undefined && this.#sessions.get(owner) === sessionId;
  }
}

/** The badge in each window's focused session controls its shortcut and palette row. */
export const visibleBadges: VisibleBadges = new VisibleBadges();
