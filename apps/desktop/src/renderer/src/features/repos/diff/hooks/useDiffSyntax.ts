import { useMemo } from "react";
import { useCodeSpanReader } from "#renderer/services/highlight/hooks/useCodeSpanReader.js";
import type { DiffModel } from "../model.js";
import { type DiffSyntax, SyntaxFiles } from "../syntax.js";

/** Keep a model's visible syntax reads across scrolling, split changes and gap expansion. */
export function useDiffSyntax(model: DiffModel, files?: SyntaxFiles): DiffSyntax {
  const reader = useCodeSpanReader();
  const sources = useMemo(() => files ?? new SyntaxFiles(reader), [files, reader]);
  return useMemo(() => ({ model, sources }), [model, sources]);
}
