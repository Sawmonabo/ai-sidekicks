import { createContext, type Context } from "react";

// Only visible pictures have a waiting place. The same limit covers reads and image decoding.
const MAX_ACTIVE_PICTURES = 6;

/** Limit simultaneous loads across windows and charge only the visible canvas to picture memory. */
export class PictureReads {
  readonly #waiting = new Set<() => void>();
  readonly #reserve: (bytes: number) => (() => void) | undefined;
  #active = 0;

  public constructor(reserve: (bytes: number) => (() => void) | undefined) {
    this.#reserve = reserve;
  }

  /** Cancel on scroll-away, returning the canvas's budget once its last load has settled. */
  public show(
    bytes: number,
    draw: (signal: AbortSignal) => Promise<void>,
    unavailable: () => void,
  ): () => void {
    const controller = new AbortController();
    const { signal } = controller;
    const begin = (): void => {
      this.#waiting.delete(begin);
      const release = this.#reserve(bytes);
      if (release === undefined) {
        unavailable();
        return;
      }
      this.#active++;
      void draw(signal)
        .catch(() => {
          if (!signal.aborted) unavailable();
        })
        .finally(() => {
          if (signal.aborted) release();
          else signal.addEventListener("abort", release, { once: true });
          this.#active--;
          this.#advance();
        });
    };
    this.#waiting.add(begin);
    this.#advance();
    return () => {
      this.#waiting.delete(begin);
      controller.abort();
    };
  }

  #advance(): void {
    while (this.#active < MAX_ACTIVE_PICTURES) {
      const next = this.#waiting.values().next();
      if (next.done) break;
      next.value();
    }
  }
}

/** The one picture reader shared by every window. */
export const PictureReadsContext: Context<PictureReads | undefined> = createContext<
  PictureReads | undefined
>(undefined);
