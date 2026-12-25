import {
  type DrawnWindowSource,
  UNDRAWN_TEXT_SOURCE_ATTRIBUTE,
} from "#renderer/components/TranscriptBodyViewport/drawn-window-sources.js";
import { MARKDOWN_TABLE_KEY_ATTRIBUTE } from "../rows/markdown/block-window/markers.js";
import { rowKeyOf, type RowSelection } from "../viewport/selection/record.js";

/**
 * A selection's two end rows as drawn. A spacer and the source it represents have the
 * same lifetime, even when a window unmounts before the reader asks for a copy.
 */
export class KeptEndRows {
  readonly #rows = new Map<string, KeptRow>();

  /** Keep the first drawing for this end. A remount can show a loading row in its place. */
  public keep(
    rowKey: string,
    row: Element,
    sourceOf: (key: string) => DrawnWindowSource | undefined,
  ): void {
    if (this.#rows.has(rowKey)) return;
    const sources = new Map<string, DrawnWindowSource>();
    for (const spacer of row.querySelectorAll(SPACER_SELECTOR)) {
      const key =
        spacer.getAttribute(MARKDOWN_TABLE_KEY_ATTRIBUTE) ??
        spacer.getAttribute(UNDRAWN_TEXT_SOURCE_ATTRIBUTE);
      if (key === null || sources.has(key)) continue;
      const source = sourceOf(key);
      if (source) sources.set(key, source);
    }
    this.#rows.set(rowKey, { element: row.cloneNode(true) as Element, sources });
  }

  /** A drag from a clamped end keeps that boundary. A fresh selection replaces both. */
  public retain(previous: RowSelection | undefined, selection: RowSelection): void {
    for (const rowKey of this.#rows.keys()) {
      const ends = [selection.start, selection.end].filter((end) => rowKeyOf(end) === rowKey);
      if (!ends.length || ends.some((end) => end !== previous?.start && end !== previous?.end)) {
        this.#rows.delete(rowKey);
      }
    }
  }

  /** The drawing that holds this end of the selection. */
  public elementOf(rowKey: string): Element | undefined {
    return this.#rows.get(rowKey)?.element;
  }

  /** The source a spacer in a kept drawing names. */
  public sourceOf(key: string): DrawnWindowSource | undefined {
    for (const row of this.#rows.values()) {
      const source = row.sources.get(key);
      if (source) return source;
    }
    return undefined;
  }

  /** Release both drawings and their sources when the selection goes. */
  public clear(): void {
    this.#rows.clear();
  }
}

interface KeptRow {
  readonly element: Element;
  readonly sources: ReadonlyMap<string, DrawnWindowSource>;
}

const SPACER_SELECTOR = `[${MARKDOWN_TABLE_KEY_ATTRIBUTE}], [${UNDRAWN_TEXT_SOURCE_ATTRIBUTE}]`;
