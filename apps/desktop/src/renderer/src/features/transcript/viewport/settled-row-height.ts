// Predict only text already in the log. The daemon's block boundaries distinguish
// code from prose without mounting a row, parsing markdown or fetching a body.

import { clearCache, layout, prepare } from "@chenglou/pretext";

import {
  lineEndOf,
  lineEndingLengthAt,
  lineStartOf,
} from "#renderer/components/Markdown/parse/line-endings.js";
import { TABLE_PIECE_CHARACTERS } from "#renderer/components/Markdown/parse/table-cut.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import { StreamedText } from "#renderer/store/session/apply/streamed-rows.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import { scaleStep, SPACE_SCALE_REM } from "#renderer/styles/palette.js";
import {
  BODY_LINE_HEIGHT,
  FONT_STACKS,
  READING_LINE_HEIGHT,
  TYPE_SCALE_REM,
} from "#renderer/styles/typography.js";
import { outputKindOf } from "../rows/bodies/output-kinds.js";
import { MESSAGE_SPACING_REM, type RowHeightKind } from "../rows/height-kind.js";
import { classifyTranscriptRow } from "../rows/kind.js";
import { BlockFlag, flagsOf } from "../rows/markdown/block-records.js";
import { FENCE_OPENER } from "../rows/markdown/block-window/estimate.js";
import { settledBlockEnds } from "../rows/markdown/settled-block.js";
import { userMessageTextOf } from "../rows/user-message.js";

/** A prepared row follows its originating log row and survives a change in column width. */
export class SettledRowHeights {
  #prepared = new WeakMap<ProjectedTranscriptRow, PreparedRow | undefined>();
  #widthPx: number | undefined;
  #rootPx = 0;

  /** Width changes take effect at the same safe publication point as fitted estimates. */
  public publish(widthPx: number | undefined, rootPx: number): boolean {
    const changed = this.#widthPx !== widthPx || this.#rootPx !== rootPx;
    if (this.#rootPx !== rootPx) this.#prepared = new WeakMap();
    this.#widthPx = widthPx;
    this.#rootPx = rootPx;
    return changed;
  }

  public heightOf(row: ProjectedTranscriptRow, kind: RowHeightKind): number | undefined {
    const width = this.#widthPx;
    if (width === undefined || width <= 0 || typeof OffscreenCanvas === "undefined") {
      return undefined;
    }
    if (kind !== "agent-message" && kind !== "user-message") return undefined;
    if (classifyTranscriptRow(row)?.kind !== kind) return undefined;
    const body = row.content?.status === "available" ? row.content.body : undefined;
    if (body instanceof StreamedText && !body.isComplete) return undefined;
    if (!this.#prepared.has(row)) {
      this.#prepared.set(row, prepareRow(row, kind === "user-message", this.#rootPx));
    }
    const prepared = this.#prepared.get(row);
    if (prepared === undefined) return undefined;
    if (prepared.widthPx === width) return prepared.heightPx;

    let height = prepared.spacingPx;
    for (const block of prepared.blocks) {
      const measure = width - block.insetPx;
      if (measure <= 0) return undefined;
      const drawn = layout(block.text, measure, block.lineHeightPx);
      height += Math.max(drawn.height, block.lineHeightPx);
    }
    prepared.widthPx = width;
    prepared.heightPx = height;
    return height;
  }

  /** The library's own shared segment widths can outlive the prepared rows. */
  public releaseWidths(): void {
    this.#prepared = new WeakMap();
    clearCache();
  }
}

interface PreparedRow {
  readonly blocks: PreparedBlock[];
  readonly spacingPx: number;
  widthPx?: number;
  heightPx?: number;
}

interface PreparedBlock {
  readonly text: ReturnType<typeof prepare>;
  readonly lineHeightPx: number;
  readonly insetPx: number;
}

function prepareRow(
  row: ProjectedTranscriptRow,
  user: boolean,
  rootPx: number,
): PreparedRow | undefined {
  const payload = projectedPayload(row);
  const attachments = payload["attachments"];
  if (Array.isArray(attachments) && attachments.length > 0) return undefined;
  const content = row.content?.status === "available" ? row.content : undefined;
  const text = user ? userMessageTextOf(row) : content?.body;
  // Match the page's synchronous piece limit. Larger bodies keep their fitted estimate
  // until the existing block window draws and measures them.
  if (text === undefined || text.length === 0 || text.length > TABLE_PIECE_CHARACTERS) {
    return undefined;
  }
  const stored = typeof text === "string" ? undefined : text;
  if (stored?.holdsEscape) return undefined;
  const markdown =
    stored === undefined ||
    outputKindOf(stored, readWireString(payload["contentType"])) === "prose";
  const starts = stored instanceof StreamedText ? stored.blockStarts : content?.blockStarts;
  const ends =
    markdown && stored !== undefined && starts !== undefined
      ? settledBlockEnds(starts, text.length)
      : [text.length];
  const size = scaleStep(TYPE_SCALE_REM, "text-sm") * rootPx;
  const gap = scaleStep(SPACE_SCALE_REM, "space-2") * rootPx;
  // Each bubble and code frame has a one-pixel border on both sides.
  const inset = 2 * (scaleStep(SPACE_SCALE_REM, "space-3") * rootPx + 1);
  const padding = 2 * (gap + 1);
  const blocks: PreparedBlock[] = [];
  let spacingPx = MESSAGE_SPACING_REM * rootPx + (user ? padding : 0);
  let from = 0;
  for (const end of ends) {
    let source = text.slice(from, end);
    from = end;
    const flags = markdown ? flagsOf(source) : 0;
    const code = (flags & BlockFlag.Fence) !== 0;
    if ((flags & BlockFlag.MayOpenDeferredFence) !== 0) return undefined;
    if (code) {
      const first = lineEndOf(source, 0);
      const stop = lineStartOf(source, source.trimEnd().length);
      if (stop <= first || !FENCE_OPENER.test(source.slice(stop))) return undefined;
      source = source
        .slice(first + lineEndingLengthAt(source, first), stop)
        .replace(/(?:\r\n?|\n)$/u, "");
      spacingPx += padding + gap;
    } else if (markdown) {
      if (flags !== 0 || source.includes("![") || source.includes("<img")) return undefined;
      source = source.trimEnd();
      if (end < text.length) spacingPx += gap;
    }
    const family = FONT_STACKS[code ? "font-mono" : "font-sans"];
    if (family === undefined) return undefined;
    const font = `${String(Math.round(size))}px ${family}`;
    blocks.push({
      text: prepare(source, font, { whiteSpace: "pre-wrap" }),
      lineHeightPx: size * (code ? BODY_LINE_HEIGHT : READING_LINE_HEIGHT),
      insetPx: (user ? inset : 0) + (code ? inset : 0),
    });
  }
  return { blocks, spacingPx };
}
