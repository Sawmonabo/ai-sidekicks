import { COMMAND_OUTPUT_TAIL_BYTES, type CommandInputEcho } from "@ai-sidekicks/contracts/command";
import { decodeTextPiece } from "#renderer/lib/text/pieces.js";
import type { PublishedText } from "#renderer/lib/text/published.js";
import { withoutResidualEscapes } from "./escape-sequences.js";
import type { AnsiLineChunkList, InputMark } from "./lines/chunks.js";

/** The provider can identify a write after the terminal has printed its response. */
export interface LiveOutput {
  readonly endOffset: number;
  readonly revision: number;
  readonly inputEcho: CommandInputEcho | undefined;
}

/**
 * Locate the byte range by measuring back from the same output end as the completed parse.
 * Check the exact text at that place, never searching for a similar line. At most a feed
 * tail is inspected, once per observed write. A missing or rewritten range has no mark.
 */
export function locateInput(
  text: PublishedText,
  chunks: AnsiLineChunkList,
  output: LiveOutput,
): InputMark | undefined {
  const echo = output.inputEcho;
  if (!echo) return undefined;
  const distance = output.endOffset - echo.startOffset;
  const size = echo.endOffset - echo.startOffset;
  if (size <= 0 || size >= distance || distance > COMMAND_OUTPUT_TAIL_BYTES) return undefined;
  const bytes = encoder.encode(text.slice(Math.max(0, text.length - distance)));
  if (bytes.length < distance) return undefined;
  const suffix = bytes.subarray(bytes.length - distance);
  const input = decodeTextPiece(suffix.subarray(0, size));
  let remaining = withoutResidualEscapes(decodeTextPiece(suffix)).length;
  for (let chunk = chunks.count - 1; chunk >= 0; chunk--) {
    const spans = chunks.chunkAt(chunk).spans;
    for (let span = spans.length - 1; span >= 0; span--) {
      const printed = spans[span]!.text;
      remaining -= printed.length;
      if (remaining > 0) continue;
      const start = -remaining;
      return printed.startsWith(input, start)
        ? { chunk, span, start, end: start + input.length }
        : undefined;
    }
  }
  return undefined;
}

const encoder = new TextEncoder();
