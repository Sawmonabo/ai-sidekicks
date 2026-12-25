// Each pending copy waits for just its current tool, and draws only the candidate file prefix.
// Completing a measurement or abandoning its copy removes the frame and releases its read.
import type { HeldValues } from "#renderer/store/session/held-values.js";
import { rootFontSizePx } from "#renderer/lib/root-font-size.js";
import { Emitter } from "#renderer/lib/emitter.js";
import {
  FOLDED_PATCH_COUNTS,
  OPEN_PATCH_FILES,
  inlineCardRegistry,
  type PatchLocation,
  type PatchMeasurement,
  type PatchProjection,
} from "#renderer/registries/inline-cards/registry.js";
import type { toolRowHeadingOf } from "./tool-heading.js";

/** The disclosures and dimensions of a selection before any read waits. */
export interface SelectedPatches {
  readonly foldedCounts: ReadonlyMap<string, NonNullable<PatchProjection["counts"]>>;
  readonly measure: (source: PatchFrameSource) => Promise<PatchProjection>;
}

/** Off-list patch measurements for one feed and its selections. */
export class OffListPatches {
  readonly #changes = new Emitter<void>("off-list patches");
  #frames: readonly PatchFrame[] = [];
  #nextKey = 0;

  public readonly subscribe = (notify: () => void): (() => void) => this.#changes.subscribe(notify);
  public readonly read = (): readonly PatchFrame[] => this.#frames;

  /** Snapshot only the reader's choices, never a patch body or a measured tree. */
  public capture(
    held: HeldValues,
    view: Window,
    rowWidthPx: number | undefined,
    flowHeightPx: number | undefined,
    signal: AbortSignal,
  ): SelectedPatches {
    const fontSizePx = rootFontSizePx(view.document);
    const opened = new Map(held.valueOf(OPEN_PATCH_FILES, () => new Map()));
    const foldedCounts = new Map(held.valueOf(FOLDED_PATCH_COUNTS, () => new Map()));
    return {
      foldedCounts,
      measure: (source) =>
        this.#measure(
          source,
          rowWidthPx,
          flowHeightPx,
          fontSizePx,
          opened.get(source.location.rowId) ?? new Set(),
          signal,
        ),
    };
  }

  /** Refuse an unmeasurable selection instead of copying just the tool's name. */
  #measure(
    source: PatchFrameSource,
    rowWidthPx: number | undefined,
    flowHeightPx: number | undefined,
    fontSizePx: number,
    openFiles: ReadonlySet<number>,
    signal: AbortSignal,
  ): Promise<PatchProjection> {
    return new Promise((resolve, reject) => {
      if (!rowWidthPx || !flowHeightPx || !inlineCardRegistry.bodyFor("patches")) {
        reject(new Error("A selected patch has no drawing area."));
        return;
      }
      const key = this.#nextKey++;
      let pending = true;
      const cancel = (): void => fail(new Error("The selected patch is no longer needed."));
      const release = (): void => {
        if (!pending) return;
        pending = false;
        signal.removeEventListener("abort", cancel);
        this.#frames = this.#frames.filter((entry) => entry.key !== key);
        this.#changes.emit();
      };
      const fail = (error: unknown): void => {
        release();
        reject(error);
      };
      const complete = (selection: PatchProjection): void => {
        release();
        resolve(selection);
      };
      if (signal.aborted) {
        cancel();
        return;
      }
      signal.addEventListener("abort", cancel, { once: true });
      const measurement = { flowHeightPx, fontSizePx, openFiles, signal, complete, fail };
      this.#frames = [...this.#frames, { key, ...source, rowWidthPx, measurement }];
      this.#changes.emit();
    });
  }
}

/** Place the measured card in exactly its tool's column, under the same run rail. */
interface PatchFrameSource {
  readonly location: PatchLocation;
  readonly heading: ReturnType<typeof toolRowHeadingOf>;
  readonly inRun: boolean;
}

interface PatchFrame extends PatchFrameSource {
  readonly key: number;
  readonly rowWidthPx: number;
  readonly measurement: PatchMeasurement;
}
