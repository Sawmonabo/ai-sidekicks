import { ReadScope } from "#renderer/lib/reads/scope.js";

/** In-flight and decoded windows have the same lifetime as their visible readers. */
export class MountedWindows<T> {
  readonly #held = new Map<number, Reading<T>>();

  public get(key: number): T | undefined {
    return this.#held.get(key)?.value;
  }

  public read(
    key: number,
    signal: AbortSignal,
    open: (signal: AbortSignal) => Promise<T>,
  ): Promise<T> {
    let held = this.#held.get(key);
    if (!held) {
      const scope = new ReadScope();
      const reading: Reading<T> = {
        scope,
        readers: 0,
        ready: open(scope.openRound().signal).then(
          (value) => {
            reading.value = value;
            return value;
          },
          (cause: unknown) => {
            throw new WindowFailure(cause, () => {
              if (this.#held.get(key) === reading) this.#held.delete(key);
            });
          },
        ),
      };
      held = reading;
      this.#held.set(key, held);
    }
    const active = held;
    active.readers++;
    const release = (): void => {
      if (--active.readers) return;
      if (this.#held.get(key) === active) this.#held.delete(key);
      active.scope.abandon();
    };
    if (signal.aborted) release();
    else signal.addEventListener("abort", release, { once: true });
    return active.ready;
  }
}

/** One retry owner per rejected read, shared by its mounted rows. */
export class WindowFailure extends Error {
  readonly #rows = new Map<() => void, { index: number | undefined; retry: () => void }>();
  readonly #evict: (() => void) | undefined;
  #first: number | undefined;

  public constructor(cause: unknown, evict?: () => void) {
    super("The patch window is unavailable.", { cause });
    this.#evict = evict;
  }

  public watch(index: number | undefined, retry: () => void, changed: () => void): () => void {
    this.#rows.set(changed, { index, retry });
    this.#notify();
    return () => {
      this.#rows.delete(changed);
      this.#notify();
    };
  }

  public get first(): number | undefined {
    return this.#first;
  }

  public retry(): void {
    this.#evict?.();
    for (const { retry } of this.#rows.values()) retry();
  }

  #notify(): void {
    let first: number | undefined;
    for (const { index } of this.#rows.values()) {
      if (index !== undefined && (first === undefined || index < first)) first = index;
    }
    if (first === this.#first) return;
    this.#first = first;
    for (const changed of this.#rows.keys()) changed();
  }
}

interface Reading<T> {
  readonly scope: ReadScope;
  readonly ready: Promise<T>;
  readers: number;
  value?: T;
}
