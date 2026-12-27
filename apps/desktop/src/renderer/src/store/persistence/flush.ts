import type { Unsubscribe, WindowSaveAction } from "#shared/preload-api.js";
import type { WindowStore } from "../window/store.js";

/** The switch prompt alone can explicitly discard a draft still held in its composer. */
export class UnsavedDraft extends Error {}

type Save = (action: WindowSaveAction) => Promise<unknown> | void;

/** A quit includes views still mounted and writes finishing after a view moved or closed. */
class PendingSaves {
  readonly #owners = new Map<
    Save,
    { isSaved: (() => boolean) | undefined; owner: WindowStore | undefined }
  >();
  readonly #writes = new Map<Promise<unknown>, string | undefined>();

  #failures = 0;

  /** Capture before focusing a prompt. A blur write may end before the final flush starts. */
  public get failures(): number {
    return this.#failures;
  }

  /** Window-local editors participate in their own close and every whole-console handoff. */
  public register(save: Save, isSaved?: () => boolean, owner?: WindowStore): Unsubscribe {
    this.#owners.set(save, { isSaved, owner });
    return () => {
      this.#owners.delete(save);
    };
  }

  public async writing<T>(write: Promise<T>, layoutPartition?: string): Promise<T> {
    this.#writes.set(write, layoutPartition);
    try {
      const value = await write;
      if (value === REFUSED) this.#failures += 1;
      return value;
    } catch (failure) {
      if (!(failure instanceof UnsavedDraft)) this.#failures += 1;
      throw failure;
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

  public async flush(
    action: WindowSaveAction,
    since = this.#failures,
    only?: WindowStore,
  ): Promise<void> {
    const results = await Promise.allSettled([
      ...[...this.#owners]
        .filter(([, { owner }]) => !only || !owner || owner === only)
        .map(([save]) => save(action)),
      ...this.#writes.keys(),
    ]);
    while (this.#writes.size > 0) {
      results.push(...(await Promise.allSettled(this.#writes.keys())));
    }
    const failures = results.filter((result) => result.status === "rejected");
    const failure = failures.find((result) => !(result.reason instanceof UnsavedDraft));
    if (failure) throw failure.reason;
    if (this.#failures !== since) throw new Error("A change could not be saved.");
    if (failures[0]) throw failures[0].reason;
    // An earlier write can succeed while another owner is still saving newer edits.
    if (import.meta.env.DEV && action === "flushForReload") {
      for (const { isSaved } of this.#owners.values()) {
        if (isSaved?.() === false) throw new Error("The desktop changed while saving.");
      }
    }
  }
}

/** Shared by every window in this console document. No draft content enters UI storage. */
export const pendingSaves: PendingSaves = new PendingSaves();

const REFUSED = Symbol("setting refused");
