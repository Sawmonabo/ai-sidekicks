// Where a code block's color spans come from. The renderer only paints them; whoever mounts it
// supplies the reader, which asks the daemon and keeps what came back.

import {
  HIGHLIGHT_SOURCE_MAX_BYTES,
  type HighlightLanguage,
} from "@ai-sidekicks/contracts/highlight";
import { jsonUtf8ByteLength } from "@ai-sidekicks/contracts/jsonrpc/byte-length";

/** One code block a reader is asked about. */
export interface CodeSpanRequest {
  readonly language: HighlightLanguage;
  readonly source: string;
}

/**
 * The color spans for code blocks: packed `[offset, length, class]` triples over the source, in
 * UTF-16 code units.
 */
export interface CodeSpanReader {
  /** The spans already held for this block, or `undefined` when none are. */
  heldSpans(request: CodeSpanRequest): Uint32Array | undefined;
  /**
   * Read this block's spans and hold them. `blockId` names the block among every block the window
   * draws, so the block's next read replaces this one while it waits. Answers `undefined` when the
   * read was refused, which the reader has already recorded; the block stays plain, since its
   * source is on screen.
   */
  readSpans(
    request: CodeSpanRequest,
    blockId: string,
    signal: AbortSignal,
  ): Promise<Uint32Array | undefined>;
}

/** The language and exact text identify both a mounted block's read and its cached answer. */
export function codeSpanKey({ language, source }: CodeSpanRequest): string {
  return `${language}\u0000${source}`;
}

/** Empty, binary and over-budget sources have no color read on any surface. */
export function canHighlight(source: string): boolean {
  return (
    source.length <= HIGHLIGHT_SOURCE_MAX_BYTES &&
    source.trim() !== "" &&
    !source.includes("\0") &&
    jsonUtf8ByteLength(source) <= HIGHLIGHT_SOURCE_MAX_BYTES
  );
}
