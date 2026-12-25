import { useEffect, useRef } from "react";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { DiffLineRow } from "../rows/model.js";
import type { DiffSide } from "../model.js";
import { syntaxKey, type DiffSyntax, type LineSyntax } from "../syntax.js";

/** Only the mounted line owns its paint. A recycled row must never paint its predecessor's spans. */
export function useDiffLineSyntax(
  syntax: DiffSyntax | undefined,
  row: DiffLineRow,
  side: DiffSide,
): { readonly code: React.RefObject<HTMLElement | null>; readonly color: LineSyntax | undefined } {
  const code = useRef<HTMLElement>(null);
  const { fileIndex, hunkIndex, source } = row;
  const lineIndex = side === "head" ? (row.pairedLineIndex ?? row.lineIndex) : row.lineIndex;
  const { value: color, publish } = useSubjectScopedState<LineSyntax | undefined>(
    syntax ?? code,
    syntaxKey({ fileIndex, hunkIndex, source, side, lineIndex }),
    () => undefined,
  );
  useEffect(() => {
    if (!code.current || !syntax) return;
    return syntax.watch({ fileIndex, hunkIndex, source, side, lineIndex }, code.current, publish);
  }, [syntax, fileIndex, hunkIndex, source, side, lineIndex, publish]);
  return { code, color };
}
