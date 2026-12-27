import type { Unsubscribe, WindowSaveAction } from "#shared/preload-api.js";

type Save = (action: WindowSaveAction) => Promise<unknown> | void;

/** A quit includes views still mounted and writes finishing after a view moved or closed. */
class PendingSaves {
  readonly #owners = new Map<Save, (() => boolean) | undefined>();
  readonly #writes = new Map<Promise<unknown>, string | undefined>();

  public register(save: Save, isSaved?: () => boolean): Unsubscribe {
    this.#owners.set(save, isSaved);
    return () => {
      this.#owners.delete(save);
    };
  }

  public async writing<T>(write: Promise<T>, layoutPartition?: string): Promise<T> {
    this.#writes.set(write, layoutPartition);
    try {
      return await write;
    } finally {
      this.#writes.delete(write);
    }
  }

  /** A blur write reports its refusal on the field. Also refuse a close waiting on that write. */
  public async setting<T>(write: Promise<T>, saved: (result: T) => boolean): Promise<T> {
    await this.writing(write.then((result) => (saved(result) ? undefined : REFUSED)));
    return write;
  }

  /** A view moving between windows waits for its previous writer's coalesced tail. */
  public async beforeLayoutRead(partition: string): Promise<void> {
    // Each writer includes its coalesced tail. A new edit can wait on this read, so
    // only join writers that were already present when the read began.
    const pending = [...this.#writes].flatMap(([write, key]) => (key === partition ? [write] : []));
    if (pending.length) await Promise.all(pending);
  }

  public async flush(action: WindowSaveAction): Promise<void> {
    const results = await Promise.allSettled([
      ...[...this.#owners.keys()].map((save) => save(action)),
      ...this.#writes.keys(),
    ]);
    while (this.#writes.size > 0) {
      results.push(...(await Promise.allSettled(this.#writes.keys())));
    }
    const failure = results.find((result) => result.status === "rejected");
    if (failure) throw failure.reason;
    if (results.some((result) => result.status === "fulfilled" && result.value === REFUSED))
      throw new Error("A setting could not be saved.");
    // An earlier write can succeed while another owner is still saving newer edits.
    if (import.meta.env.DEV && action === "flushForReload") {
      for (const isSaved of this.#owners.values()) {
        if (isSaved?.() === false) throw new Error("The desktop changed while saving.");
      }
    }
  }
}

/** Shared by every window in this console document. No draft content enters UI storage. */
export const pendingSaves: PendingSaves = new PendingSaves();

const REFUSED = Symbol("setting refused");
