// The color spans one code block paints: what the reader already holds at once, else one read,
// which a block that moves on or unmounts abandons. The block keeps one id for its life, so each
// read for its next version replaces the one before it while that one waits in the daemon.

import { useEffect, useLayoutEffect, useMemo, useState } from "react";

import type { HighlightLanguage } from "@ai-sidekicks/contracts/highlight";

import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import {
  canHighlight,
  codeSpanKey,
  type CodeSpanReader,
  type HeldCodeSpans,
} from "../code-span-reader.js";

/**
 * The packed spans for this block — `[offset, length, class]` triples over the source,
 * in UTF-16 code units — or `undefined` while it has none to paint.
 */
export function useCodeSpans(
  source: string | undefined,
  language: HighlightLanguage | undefined,
  reader: CodeSpanReader,
  whenUnselected: (paint: () => void) => (() => void) | undefined,
  kind: "file" | "fence" = "file",
): Uint32Array | undefined {
  const blockKey =
    source === undefined || language === undefined ? undefined : codeSpanKey({ language, source });
  const readScope = useReadScope(reader, blockKey);
  const [initialScope] = useState(readScope);
  const [blockId] = useState(() => crypto.randomUUID());
  const fence = kind === "fence";
  const held = useMemo(
    () =>
      source !== undefined && language !== undefined
        ? reader.heldSpans({ language, source }, fence && readScope === initialScope)
        : undefined,
    [reader, language, source, fence, readScope, initialScope],
  );
  // A block owns its last paint while a new read is in flight. A changed source
  // may use it only when the same language and every completed line still match.
  const { value: painted, publish } = useSubjectScopedState<HeldCodeSpans | undefined>(
    reader,
    fence ? language : blockKey,
    () => (readScope === initialScope ? held : undefined),
  );
  const exact = held?.key === blockKey ? held : undefined;
  const upToDate = painted?.key === blockKey;

  useLayoutEffect(() => {
    if (exact && !upToDate) return whenUnselected(() => publish(exact));
  }, [exact, upToDate, publish, whenUnselected]);

  useEffect(() => {
    if (
      exact ||
      upToDate ||
      language === undefined ||
      source === undefined ||
      blockKey === undefined ||
      (fence && !canHighlight(source))
    )
      return;
    const round = readScope.openRound();
    let cancel: (() => void) | undefined;
    void reader.readSpans({ language, source }, blockId, round.signal).then((spans) => {
      if (spans === undefined || !round.isCurrent) return;
      cancel = whenUnselected(() => {
        round.settle(() => publish({ key: blockKey, spans }));
      });
    });
    return () => cancel?.();
  }, [
    reader,
    readScope,
    exact,
    upToDate,
    publish,
    blockId,
    language,
    source,
    whenUnselected,
    blockKey,
    fence,
  ]);

  if (upToDate) return painted?.spans;
  return fence && painted?.key.endsWith("\n") && blockKey?.startsWith(painted.key)
    ? painted.spans
    : undefined;
}
