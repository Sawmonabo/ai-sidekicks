import { createContext, useContext, useLayoutEffect, type Context } from "react";
import { useLatestRef } from "./useLatestRef.js";

const ORDER = ["list", "view", "pane"] as const;

/** Each window offers its own mounted lists, session dismissal order and pane close. */
export class BrowserBackSteps {
  readonly #surfaces = new Set<Surface>();

  public offer(surface: Surface): () => void {
    this.#surfaces.add(surface);
    return () => {
      this.#surfaces.delete(surface);
    };
  }

  /** Run the most recently offered visible close action at the first applicable level. */
  public dismiss(): boolean {
    const newest = [...this.#surfaces].reverse();
    for (const step of ORDER) {
      for (const surface of newest) {
        if (surface.step !== step) continue;
        const close = surface.read();
        if (!close) continue;
        close();
        return true;
      }
    }
    return false;
  }
}

/** The dismissal order for controls mounted in the current window. */
export const BrowserBackContext: Context<BrowserBackSteps | undefined> = createContext<
  BrowserBackSteps | undefined
>(undefined);

/** Offer only a close action. It may decline when the control is covered. */
export function useBrowserBack(step: Surface["step"], read: Surface["read"] | undefined): void {
  const steps = useContext(BrowserBackContext);
  const latest = useLatestRef(read);
  const open = read !== undefined;
  useLayoutEffect(() => {
    if (open) return steps?.offer({ step, read: () => latest.current?.() });
    return undefined;
  }, [steps, latest, open, step]);
}

interface Surface {
  readonly step: (typeof ORDER)[number];
  readonly read: () => (() => void) | undefined;
}
