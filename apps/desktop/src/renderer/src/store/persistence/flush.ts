import type { Unsubscribe } from "#shared/preload-api.js";

/** A quit includes views still mounted and writes finishing after a view moved or closed. */
class PendingSaves {
  readonly #owners = new Set<() => Promise<unknown> | void>();
  readonly #writes = new Map<Promise<unknown>, string | undefined>();

  public register(save: () => Promise<unknown> | void): Unsubscribe {
    this.#owners.add(save);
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

  /** A view moving between windows waits for its previous writer's coalesced tail. */
  public async beforeLayoutRead(partition: string): Promise<void> {
    for (;;) {
      const pending = [...this.#writes].flatMap(([write, key]) =>
        key === partition ? [write] : [],
      );
      if (pending.length === 0) return;
      await Promise.all(pending);
    }
  }

  public async flush(): Promise<void> {
    const results = await Promise.allSettled([...this.#owners].map((save) => save()));
    while (this.#writes.size > 0) {
      results.push(...(await Promise.allSettled(this.#writes.keys())));
    }
    const failure = results.find((result) => result.status === "rejected");
    if (failure) throw failure.reason;
  }
}

/** Shared by every window in this console document. No draft content enters UI storage. */
export const pendingSaves: PendingSaves = new PendingSaves();
