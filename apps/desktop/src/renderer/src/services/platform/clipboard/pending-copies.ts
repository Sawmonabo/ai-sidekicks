import type { ClipboardContent } from "#shared/preload-api.js";

/**
 * The content just written, a copy which had no content, or a failure or replacement
 * where the previous clipboard must not be pasted.
 */
export type PendingCopyOutcome = ClipboardContent | "given-up" | "failed";

/** A held paste follows the latest system copy, even when an earlier build is still busy. */
export class PendingClipboardCopies {
  #pending: Promise<PendingCopyOutcome> | undefined;
  #replace: (() => void) | undefined;
  #waiting: Promise<PendingCopyOutcome> | undefined;
  #release: ((outcome: PendingCopyOutcome) => void) | undefined;

  public get isPending(): boolean {
    return this.#pending !== undefined;
  }

  /** All pastes held during the same run of copies wait for its newest request. */
  public async settled(): Promise<PendingCopyOutcome | undefined> {
    if (this.#pending === undefined) return undefined;
    this.#waiting ??= new Promise((resolve) => {
      this.#release = resolve;
    });
    return await this.#waiting;
  }

  /** Only the newest outcome may release held pastes. The supplied promise never rejects. */
  public hold(outcome: Promise<PendingCopyOutcome>, replace?: () => void): () => void {
    this.#replace?.();
    this.#pending = outcome;
    this.#replace = replace;
    void outcome.then((result) => {
      if (this.#pending !== outcome) return;
      this.#pending = undefined;
      this.#release?.(result);
      this.#waiting = undefined;
      this.#release = undefined;
    });
    // Adding formatting can outlive the plain write that released pending pastes.
    return () => {
      if (this.#replace === replace) this.#replace = undefined;
    };
  }

  /** A trusted native Copy or Cut already claimed the system clipboard in one of our windows. */
  public copiedInBrowser(): void {
    if (this.isPending || this.#replace) this.hold(Promise.resolve("failed"));
  }
}
