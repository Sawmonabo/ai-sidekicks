import { useEffect, useRef } from "react";
import { useSyntaxSelection } from "#renderer/components/Markdown/highlight/hooks/useSyntaxSelection.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { IntralineReading } from "../intraline/segment-cache.js";
import type { DiffLineRow } from "../rows/model.js";
import type { DiffSide } from "../model.js";
import { syntaxKey, type DiffSyntax, type LineSyntax } from "../syntax.js";

/** Deliver late syntax and word marks to this line only, once its text is free to change. */
export function useDiffLineSyntax(
  syntax: DiffSyntax | undefined,
  row: DiffLineRow,
  side: DiffSide,
  reading: IntralineReading,
): LinePaint & { readonly code: React.RefObject<HTMLElement | null> } {
  const code = useRef<HTMLElement>(null);
  const whenUnselected = useSyntaxSelection(code);
  const { fileIndex, hunkIndex, source } = row;
  const file = syntax?.sources.forFile(syntax, fileIndex);
  const lineIndex = side === "head" ? (row.pairedLineIndex ?? row.lineIndex) : row.lineIndex;
  const { value, publish } = useSubjectScopedState<LinePaint>(
    file ?? code,
    syntaxKey({ hunkIndex, source, side, lineIndex }),
    () => ({ color: undefined, reading }),
  );
  useEffect(() => {
    if (!file) return;
    let cancel: (() => void) | undefined;
    const release = file.watch({ hunkIndex, source, side, lineIndex }, (color) => {
      cancel?.();
      cancel = whenUnselected(() => publish((previous) => ({ ...previous, color })));
    });
    return () => {
      cancel?.();
      release?.();
    };
  }, [file, hunkIndex, source, side, lineIndex, publish, whenUnselected]);

  useEffect(() => {
    // An unpaired row gets a fresh plain reading on every render. Only the worker can
    // add marks to a mounted line, and a cache eviction cannot take visible marks away.
    if (!file || reading === value.reading || !reading.segments.some((part) => part.changed)) {
      return;
    }
    return whenUnselected(() => publish((previous) => ({ ...previous, reading })));
  }, [file, reading, value.reading, publish, whenUnselected]);
  return { code, color: value.color, reading: file ? value.reading : reading };
}

interface LinePaint {
  readonly color: LineSyntax | undefined;
  readonly reading: IntralineReading;
}
