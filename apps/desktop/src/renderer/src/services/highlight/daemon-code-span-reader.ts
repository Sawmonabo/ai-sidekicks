// The code blocks' color spans, read from the daemon with `highlight.read` once and kept in a
// cache shared by every code block in the window, so a block drawn again paints at once and asks
// nothing. A refused read leaves the block plain, since the source is already on screen, and goes
// to the window's diagnostic capture.

import {
  codeSpanKey,
  type CodeSpanReader,
  type CodeSpanRequest,
} from "#renderer/components/Markdown/highlight/code-span-reader.js";
import { ByteBoundedCache } from "#renderer/lib/byte-bounded-cache.js";
import type { Clock } from "#renderer/lib/clock.js";
import {
  diagnosticStampAt,
  windowDiagnosticCapture,
} from "#renderer/lib/diagnostic-capture/capture.js";
import { isReadAbandoned, ReadScope, settleUnlessAbandoned } from "#renderer/lib/reads/scope.js";
import { callDaemon } from "../daemon/reply.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { codeSpanCacheByteCap } from "./code-span-cache-cap.js";

/** A window's code-span reader. Equal requests share one call and one packed reply. */
export class DaemonCodeSpanReader implements CodeSpanReader {
  readonly #bridge: PlatformBridge;
  readonly #clock: Clock;
  readonly #cache: SpanCache;

  public constructor(bridge: PlatformBridge, clock: Clock) {
    this.#bridge = bridge;
    this.#clock = clock;
    this.#cache = codeSpanCaches.cacheFor(bridge);
  }

  public heldSpans(request: CodeSpanRequest): Uint32Array | undefined {
    return this.#cache.spans.get(codeSpanKey(request));
  }

  public async readSpans(
    request: CodeSpanRequest,
    blockId: string,
    signal: AbortSignal,
  ): Promise<Uint32Array | undefined> {
    if (signal.aborted) return undefined;
    const key = codeSpanKey(request);
    const { spans, pending, blocks, inUse } = this.#cache;
    const previous = blocks.get(blockId);
    const held = spans.get(key);
    if (held !== undefined) {
      previous?.release();
      return held;
    }
    // A block can move on while other blocks still need its call. Keep the transport ID
    // reserved until the last reader releases it, so supersession cannot strand those blocks.
    if (previous && previous.key !== key) previous.release();
    let read = pending.get(key);
    if (!read) {
      const id = inUse.has(blockId) ? crypto.randomUUID() : blockId;
      inUse.add(id);
      const scope = new ReadScope();
      const answer = this.#fetch(request, id, scope.openRound().signal);
      read = { scope, id, answer, readers: 0 };
      pending.set(key, read);
    }
    read.readers += 1;
    // A second visit to the same content takes its place before releasing the first.
    if (previous?.key === key) previous.release();
    const visit = new ReadScope();
    const release = (): void => {
      if (visit.isAbandoned) return;
      visit.abandon();
      signal.removeEventListener("abort", release);
      blocks.delete(blockId);
      read.readers -= 1;
      if (read.readers === 0) {
        pending.delete(key);
        inUse.delete(read.id);
        read.scope.abandon();
      }
    };
    blocks.set(blockId, { key, release });
    signal.addEventListener("abort", release, { once: true });
    if (isReadAbandoned(signal)) release();
    try {
      const result = await settleUnlessAbandoned(read.answer, visit.openRound().signal);
      return result.status === "settled" && !visit.isAbandoned ? result.value : undefined;
    } finally {
      release();
    }
  }

  async #fetch(
    request: CodeSpanRequest,
    blockId: string,
    signal: AbortSignal,
  ): Promise<Uint32Array | undefined> {
    const reply = await callDaemon(
      this.#bridge,
      "highlight.read",
      { language: request.language, source: request.source, blockId },
      { signal },
    );
    if (signal.aborted) return undefined;
    if (reply.status === "refused") {
      windowDiagnosticCapture.record({
        at: diagnosticStampAt(this.#clock),
        severity: "warning",
        source: "services/highlight",
        kind: "highlight-read-refused",
        detail: `${reply.refusal.code}: ${reply.refusal.detail}`,
      });
      return undefined;
    }
    const spans = Uint32Array.from(reply.value.spans);
    this.#cache.spans.set(codeSpanKey(request), spans);
    return spans;
  }
}

interface SpanCache {
  readonly spans: ByteBoundedCache<Uint32Array>;
  readonly pending: Map<string, PendingRead>;
  readonly blocks: Map<string, { readonly key: string; readonly release: () => void }>;
  readonly inUse: Set<string>;
}

interface PendingRead {
  readonly scope: ReadScope;
  readonly id: string;
  readonly answer: Promise<Uint32Array | undefined>;
  readers: number;
}

/**
 * Every code block's spans, keyed by language and source and charged their bytes: one cache per
 * bridge, sized from the physical memory it reports, so a window's blocks share one budget.
 * Held weakly by bridge, so a lookup is a memo a render may repeat or abandon.
 */
class CodeSpanCaches {
  readonly #cachesByBridge = new WeakMap<PlatformBridge, SpanCache>();

  public cacheFor(bridge: PlatformBridge): SpanCache {
    let cache = this.#cachesByBridge.get(bridge);
    if (cache === undefined) {
      cache = {
        spans: new ByteBoundedCache<Uint32Array>(
          codeSpanCacheByteCap(bridge.app.physicalMemoryBytes),
          (spans) => spans.byteLength,
        ),
        pending: new Map(),
        blocks: new Map(),
        inUse: new Set(),
      };
      this.#cachesByBridge.set(bridge, cache);
    }
    return cache;
  }
}

const codeSpanCaches = new CodeSpanCaches();
