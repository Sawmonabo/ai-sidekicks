// The color spans one code block paints: what the reader already holds at once, else one read,
// which a block that moves on or unmounts abandons. The block keeps one id for its life, so each
// read for its next version replaces the one before it while that one waits in the daemon.

import { useEffect, useLayoutEffect, useMemo, useState } from "react";

import type { HighlightLanguage } from "@ai-sidekicks/contracts/highlight";

import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { codeSpanKey, type CodeSpanReader } from "../code-span-reader.js";

/**
 * The packed spans for this block — `[offset, length, class]` triples over the source,
 * in UTF-16 code units — or `undefined` while it has none to paint.
 */
export function useCodeSpans(
  source: string | undefined,
  language: HighlightLanguage | undefined,
  reader: CodeSpanReader,
  whenUnselected: (paint: () => void) => (() => void) | undefined,
): Uint32Array | undefined {
  const blockKey =
    source === undefined || language === undefined ? undefined : codeSpanKey({ language, source });
  const readScope = useReadScope(reader, blockKey);
  const [initialScope] = useState(readScope);
  const [blockId] = useState(() => crypto.randomUUID());
  const held = useMemo(
    () =>
      source === undefined || language === undefined
        ? undefined
        : reader.heldSpans({ language, source }),
    [reader, language, source],
  );
  const { value: painted, publish } = useSubjectScopedState<Uint32Array | undefined>(
    readScope,
    undefined,
    () => (readScope === initialScope ? held : undefined),
  );

  // An existing fence can gain a language when it settles. Unlike a fresh mount, even
  // a cache hit must wait for a selection over its plain text.
  useLayoutEffect(() => {
    if (held !== undefined && painted !== held) return whenUnselected(() => publish(held));
  }, [held, painted, publish, whenUnselected]);

  useEffect(() => {
    if (
      held !== undefined ||
      painted !== undefined ||
      language === undefined ||
      source === undefined
    ) {
      return;
    }
    const round = readScope.openRound();
    let cancel: (() => void) | undefined;
    void reader.readSpans({ language, source }, blockId, round.signal).then((spans) => {
      if (spans === undefined || !round.isCurrent) return;
      cancel = whenUnselected(() => {
        round.settle(() => publish(spans));
      });
    });
    return () => cancel?.();
  }, [reader, readScope, held, painted, publish, blockId, language, source, whenUnselected]);

  return painted;
}
