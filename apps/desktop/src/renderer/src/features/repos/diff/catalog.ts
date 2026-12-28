// File metadata, filter ranks and rows all address one selected comparison.
// Subscribers share in-flight reads. Clean pages have a separate byte budget.
import { DIFF_FILE_GROUP, type DiffCatalogFile } from "@ai-sidekicks/contracts/git/local";
import { ByteBoundedCache } from "#renderer/lib/byte-bounded-cache.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { Clock } from "#renderer/lib/clock.js";
import { ReadScope } from "#renderer/lib/reads/scope.js";
import type { ReviewComparison } from "#renderer/store/review-comparison.js";
import { MountedWindows, WindowFailure } from "./windows.js";

/** The file directory of the selected comparison. The viewport owns the current projection. */
export class FileGroups {
  static #nextId = 0;
  public readonly comparison: ReviewComparison;
  public readonly count: number;
  readonly #id = FileGroups.#nextId++;
  readonly #keys = new Set<string>();
  #closed = false;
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

  /** A reduction may hit many cached pages without yielding to a browser task. */
  public async *scan(
    clock: Clock,
    signal: AbortSignal,
  ): AsyncGenerator<{ readonly first: number; readonly files: Page }> {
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
