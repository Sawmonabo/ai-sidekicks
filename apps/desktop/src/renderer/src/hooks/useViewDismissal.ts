import { createContext, useCallback, useContext, useLayoutEffect } from "react";
import {
  isPlainEscape,
  isTerminalTarget,
  isVisibleKeyTarget,
} from "#renderer/lib/editable-target.js";
import { useLatestRef } from "./useLatestRef.js";

/** These controls can stay open after focus moves elsewhere in the same session view. */
const ORDER = ["rewind", "question", "reader", "find", "preview", "fullWidth", "fork"] as const;
export interface DismissalView {
  readonly root: React.RefObject<HTMLElement | null>;
  readonly dismissals: ViewDismissals;
}
/** Each split or detached pane holds only its own mounted controls. */
export class ViewDismissals {
  readonly #entries = new Set<Dismissal>();

  public offer(entry: Dismissal): () => void {
    this.#entries.delete(entry);
    this.#entries.add(entry);
    return () => {
      this.#entries.delete(entry);
    };
  }

  public first(
    event: Pick<KeyboardEvent, "target">,
  ): { step: Step; dismiss: () => void } | undefined {
    const newest = [...this.#entries].reverse();
    for (const step of ORDER) {
      for (const entry of newest) {
        if (entry.step !== step) continue;
        const dismiss = entry.read(event);
        if (dismiss) return { step, dismiss };
      }
    }
    return undefined;
  }
}

type Step = (typeof ORDER)[number];

type ReadDismissal = (event: Pick<KeyboardEvent, "target">) => (() => void) | undefined;

interface Dismissal {
  readonly step: Step;
  readonly read: ReadDismissal;
}

export const ViewDismissalsContext: React.Context<DismissalView | undefined> = createContext<
  DismissalView | undefined
>(undefined);

/** Offer a mounted control to its view, or take Escape locally in a standalone pane. */
export function useViewDismissal(
  step: Exclude<Step, "find">,
  read: ReadDismissal,
): React.KeyboardEventHandler<HTMLElement> | undefined {
  const dismissals = useContext(ViewDismissalsContext)?.dismissals;
  const latest = useLatestRef(read);
  useLayoutEffect(
    () => dismissals?.offer({ step, read: (event) => latest.current(event) }),
    [dismissals, step, latest],
  );
  if (dismissals) return undefined;
  return (event) => {
    const key = event.nativeEvent;
    if (isTerminalTarget(key.target) || !isPlainEscape(key)) return;
    const dismiss = read(key);
    if (!dismiss) return;
    event.preventDefault();
    event.stopPropagation();
    if (!event.repeat) dismiss();
  };
}

/** Several find boxes can be open. Prefer the most recently focused visible box. */
export function useFindDismissal(close: () => void): React.RefCallback<HTMLDivElement> {
  const dismissals = useContext(ViewDismissalsContext)?.dismissals;
  const latest = useLatestRef(close);
  return useCallback(
    (box: HTMLDivElement | null) => {
      if (!box || !dismissals) return;
      const entry: Dismissal = {
        step: "find",
        read: () => (isVisibleKeyTarget(box) ? latest.current : undefined),
      };
      const release = dismissals.offer(entry);
      const focus = (): void => {
        dismissals.offer(entry);
      };
      box.addEventListener("focusin", focus);
      return () => {
        box.removeEventListener("focusin", focus);
        release();
      };
    },
    [dismissals, latest],
  );
}
