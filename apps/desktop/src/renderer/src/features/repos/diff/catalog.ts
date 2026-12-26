// File metadata, filter ranks and rows all address one selected comparison.
// Subscribers share in-flight reads. Clean pages have a separate byte budget.
import { DIFF_FILE_GROUP, type DiffCatalogFile } from "@ai-sidekicks/contracts/git/local";
import { ByteBoundedCache } from "#renderer/lib/byte-bounded-cache.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { Clock } from "#renderer/lib/clock.js";
import { ReadScope } from "#renderer/lib/reads/scope.js";
import type { ReviewLine } from "./review.js";
import type { ReviewComparison, ReviewFile } from "#renderer/store/session/composer-requests.js";
import { MountedWindows, WindowFailure } from "./hunk/pages.js";
import type { DiffModel } from "./model.js";

/** A repeat press on the same file starts a distinct visit. */
export type ReviewFileVisit = ReviewFile & { readonly visit: number };

/** The file directory of the selected comparison. The viewport owns the current projection. */
export class FileCatalog {
  static #nextId = 0;
  public readonly comparison: ReviewComparison;
  public readonly count: number;
  public opening?: string;
  /** The latest committed navigation can change without another daemon read. */
  public displayed?: {
    readonly file: ReviewFileVisit | undefined;
    readonly target: ReviewLine | undefined;
  };
  public anchor?: string;
  public viewport?: { readonly first: number; readonly last: number };
  readonly #id = FileCatalog.#nextId++;
  readonly #keys = new Set<string>();
  #closed = false;
  #current: DiffModel | undefined;
  readonly #cache: ByteBoundedCache<Cached>;
  readonly #pending = new MountedWindows<Page>();

  public constructor(comparison: ReviewComparison, bridge: PlatformBridge) {
    this.comparison = comparison;
    this.count = comparison.fileCount;
    let shared = caches.get(bridge);
    if (!shared) {
      const mib = 1024 * 1024;
      const bytes = Math.floor(bridge.app.physicalMemoryBytes / 512);
      shared = new ByteBoundedCache<Cached>(
        Math.min(64 * mib, Math.max(16 * mib, bytes)),
        ({ page }) => JSON.stringify(page).length * 2,
        ({ key, keys }) => keys.delete(key),
      );
      caches.set(bridge, shared);
    }
    this.#cache = shared;
  }

  public release(): void {
    this.#closed = true;
    for (const key of this.#keys) this.#cache.delete(key);
    this.comparison.release();
  }

  /** The last committed window can be reused on refresh and when leaving the Notes tab. */
  public get current(): DiffModel | undefined {
    return this.#current;
  }

  public set current(model: DiffModel) {
    this.#current = model;
  }

  /** Resolve one logical group even when a long path shortened a transport page. */
  public async group(first: number, signal: AbortSignal): Promise<Page> {
    signal.throwIfAborted();
    const key = [this.#id, first].join("/");
    const hit = this.#cache.get(key);
    if (hit) return hit.page;
    const scope = new ReadScope();
    try {
      const until = AbortSignal.any([signal, scope.openRound().signal]);
      const result = await this.#pending.read(first, until, async (reader) => {
        const end = Math.min(this.count, first + DIFF_FILE_GROUP);
        const page: DiffCatalogFile[] = [];
        while (first + page.length < end) {
          const start = first + page.length;
          const files = await this.comparison.files(start, end - start, reader);
          reader.throwIfAborted();
          page.push(...files);
        }
        if (!this.#closed) {
          this.#cache.set(key, { page, key, keys: this.#keys });
          if (this.#cache.get(key)) this.#keys.add(key);
        }
        return page;
      });
      signal.throwIfAborted();
      return result;
    } catch (error) {
      throw error instanceof WindowFailure ? error.cause : error;
    } finally {
      scope.abandon();
    }
  }

  /** Seek a literal path, including deleted files, without opening any patch text. */
  public async find(
    path: string,
    signal: AbortSignal,
    checked?: number,
  ): Promise<number | undefined> {
    signal.throwIfAborted();
    if (!this.count) return;
    const visible = this.current;
    const local = visible?.files.findIndex((file) => file.path === path);
    if (local !== undefined && local >= 0) return (visible?.firstFile ?? 0) + local;
    const ordinal = checked ?? (await this.comparison.find(path, signal));
    if (ordinal === undefined) return;
    const first = groupStart(ordinal);
    const page = await this.group(first, signal);
    if (page[ordinal - first]?.file.path !== path)
      throw new Error("The selected path has changed.");
    return ordinal;
  }

  /** A reduction may hit many cached pages without yielding to a browser task. */
  public async *scan(clock: Clock, signal: AbortSignal) {
    let since = clock.now();
    for (let first = 0; first < this.count; first += DIFF_FILE_GROUP) {
      if (clock.now() - since >= 8) {
        await new Promise<void>((resolve) => {
          const handle = clock.scheduleFrame(() => {
            signal.removeEventListener("abort", stop);
            resolve();
          });
          function stop(): void {
            clock.cancel(handle);
            resolve();
          }
          if (signal.aborted) stop();
          else signal.addEventListener("abort", stop, { once: true });
        });
        since = clock.now();
      }
      yield { first, files: await this.group(first, signal) };
    }
  }
}

/** File groups share one address across path lookup, list and patch windows. */
export function groupStart(ordinal: number): number {
  return ordinal - (ordinal % DIFF_FILE_GROUP);
}

type Page = readonly DiffCatalogFile[];

interface Cached {
  readonly key: string;
  readonly keys: Set<string>;
  readonly page: Page;
}

const caches = new WeakMap<PlatformBridge, ByteBoundedCache<Cached>>();
