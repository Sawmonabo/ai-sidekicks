// The console document owns one quiet period across all its windows. Nothing is armed
// until a parser grows past its allowance, pictures leave the screen or a transcript drops rows.

import { recordRejectedRequest } from "./diagnostic-capture/rejected-request-record.js";
import { pictureCacheByteCap } from "./picture-cache-cap.js";

/** Wait out a scroll or quick switch back to a session before returning unused memory. */
const QUIET_DWELL_MS = 30_000;

/** A busy owner can defer its replacement to the next quiet period. */
type Trim = () => boolean;

class QuietTrim {
  readonly #waiting = new Set<Trim>();
  #growthLimit = Infinity;
  #view: Window | undefined;
  #isLive = false;
  #lastActivity = 0;
  #timer: ReturnType<typeof setTimeout> | undefined;
  #idle: number | undefined;
  public readonly noteActivity = (): void => {
    if (this.#waiting.size > 0) this.#lastActivity = performance.now();
  };

  /** Each instance can grow by a quarter of the inspector's picture budget above startup. */
  public attach(view: Window, physicalMemoryBytes: number): () => void {
    this.#growthLimit = Math.floor(pictureCacheByteCap(physicalMemoryBytes) / 4);
    this.#view = view;
    return () => {
      this.#stop();
      this.#waiting.clear();
      this.#view = undefined;
      this.#growthLimit = Infinity;
      this.#isLive = false;
    };
  }

  public setLive(isLive: boolean): void {
    if (this.#isLive === isLive) return;
    this.#isLive = isLive;
    if (isLive) {
      this.#stop();
    } else {
      this.noteActivity();
      this.#schedule();
    }
  }

  public observeGrowth(bytes: number, replace: Trim): void {
    if (bytes > this.#growthLimit) this.request(replace);
    else this.noteActivity();
  }

  public request(trim: Trim): void {
    this.#waiting.add(trim);
    this.noteActivity();
    this.#schedule();
  }

  public cancel(trim: Trim): void {
    this.#waiting.delete(trim);
    if (this.#waiting.size === 0) this.#stop();
  }

  #stop(): void {
    clearTimeout(this.#timer);
    this.#timer = undefined;
    if (this.#idle !== undefined) {
      this.#view?.cancelIdleCallback(this.#idle);
      this.#idle = undefined;
    }
  }

  #schedule(): void {
    if (
      this.#isLive ||
      this.#waiting.size === 0 ||
      this.#timer !== undefined ||
      this.#idle !== undefined
    ) {
      return;
    }
    const remaining = this.#lastActivity + QUIET_DWELL_MS - performance.now();
    this.#timer = setTimeout(
      () => {
        this.#timer = undefined;
        // There is no timeout fallback. A busy renderer keeps its current instances.
        if (this.#view === undefined) {
          this.#run();
        } else {
          this.#idle = this.#view.requestIdleCallback(() => this.#run());
        }
      },
      Math.max(0, Math.ceil(remaining)),
    );
  }

  #run(): void {
    this.#idle = undefined;
    if (!this.#isLive && performance.now() - this.#lastActivity >= QUIET_DWELL_MS) {
      for (const trim of this.#waiting) {
        try {
          if (trim()) this.#waiting.delete(trim);
        } catch (error: unknown) {
          this.#waiting.delete(trim);
          recordRejectedRequest("lib/quiet-trim", "trim-failed", error);
        }
      }
      this.noteActivity();
    }
    this.#schedule();
  }
}

/** Schedules parser replacement, picture release and transcript measurement cleanup together. */
export const quietTrim = new QuietTrim();
