import type { Unsubscribe, WindowSaveAction } from "#shared/preload-api.js";

/** The switch prompt alone can explicitly discard a draft still held in its composer. */
export class UnsavedDraft extends Error {}

type Save = (action: WindowSaveAction) => Promise<unknown> | void;

/** A quit includes views still mounted and writes finishing after a view moved or closed. */
class PendingSaves {
  readonly #owners = new Map<
    Save,
    { isSaved: (() => boolean) | undefined; owner: Window | undefined }
  >();
  readonly #writes = new Map<
    Promise<unknown>,
    { partition: string | undefined; owner: Window | undefined }
  >();
  readonly #windowFailures = new WeakMap<Window, number>();

  #failures = 0;
  #sharedFailure = 0;

  /** Capture before focusing a prompt. A blur write may end before the final flush starts. */
  public get failures(): number {
    return this.#failures;
  }

  /** A close watches the newest refusal in this window or from shared state. */
  public failuresFor(owner: Window): number {
    return Math.max(this.#sharedFailure, this.#windowFailures.get(owner) ?? 0);
  }

  /** Window-local editors participate in their own close and every whole-console handoff. */
  public register(save: Save, isSaved?: () => boolean, owner?: Window): Unsubscribe {
    this.#owners.set(save, { isSaved, owner });
    return () => {
      this.#owners.delete(save);
    };
  }

  public async writing<T>(write: Promise<T>, partition?: string, owner?: Window): Promise<T> {
    this.#writes.set(write, { partition, owner });
    try {
      const value = await write;
      if (value === REFUSED) this.#failed(owner);
      return value;
    } catch (failure) {
      if (!(failure instanceof UnsavedDraft)) this.#failed(owner);
      throw failure;
    } finally {
      this.#writes.delete(write);
    }
  }

  /** A blur write reports its refusal on the field. Also refuse a close waiting on that write. */
  public async setting<T>(
    write: Promise<T>,
    saved: (result: T) => boolean,
    owner: Window,
  ): Promise<T> {
    await this.writing(
      write.then((result) => (saved(result) ? undefined : REFUSED)),
      undefined,
      owner,
    );
    return write;
  }

  /** A view moving between windows waits for its previous writer's coalesced tail. */
  public async beforeLayoutRead(partition: string): Promise<void> {
    // Each writer includes its coalesced tail. A new edit can wait on this read, so
    // only join writers that were already present when the read began.
    const pending = [...this.#writes].flatMap(([write, held]) =>
      held.partition === partition ? [write] : [],
    );
    if (pending.length) await Promise.all(pending);
  }

  public async flush(action: WindowSaveAction, since?: number, only?: Window): Promise<void> {
    const failuresNow = () => (only ? this.failuresFor(only) : this.#failures);
    const initial = since ?? failuresNow();
    const applies = (owner: Window | undefined) => !only || !owner || owner === only;
    const pending = () =>
      [...this.#writes].flatMap(([write, { owner }]) => (applies(owner) ? [write] : []));
    const results = await Promise.allSettled([
      ...[...this.#owners].filter(([, { owner }]) => applies(owner)).map(([save]) => save(action)),
      ...pending(),
    ]);
    for (let writes = pending(); writes.length > 0; writes = pending()) {
      results.push(...(await Promise.allSettled(writes)));
    }
    const failures = results.filter((result) => result.status === "rejected");
    const failure = failures.find((result) => !(result.reason instanceof UnsavedDraft));
    if (failure) throw failure.reason;
    if (failuresNow() !== initial) throw new Error("A change could not be saved.");
    if (failures[0]) throw failures[0].reason;
    // An earlier write can succeed while another owner is still saving newer edits.
    if (import.meta.env.DEV && action === "flushForReload") {
      for (const { isSaved } of this.#owners.values()) {
        if (isSaved?.() === false) throw new Error("The desktop changed while saving.");
      }
    }
  }

  #failed(owner: Window | undefined): void {
    this.#failures += 1;
    if (owner) this.#windowFailures.set(owner, this.#failures);
    else this.#sharedFailure = this.#failures;
  }
}

/** Shared by every window in this console document. No draft content enters UI storage. */
export const pendingSaves: PendingSaves = new PendingSaves();

const REFUSED = Symbol("setting refused");
