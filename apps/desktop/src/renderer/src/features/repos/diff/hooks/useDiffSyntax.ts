import { useMemo } from "react";
import { useCodeSpanReader } from "#renderer/services/highlight/hooks/useCodeSpanReader.js";
import type { DiffModel } from "../model.js";
import { DiffSyntax } from "../syntax.js";

/** Keep a model's visible syntax reads across scrolling, split changes and gap expansion. */
export function useDiffSyntax(model: DiffModel): DiffSyntax {
  const reader = useCodeSpanReader();
  return useMemo(() => new DiffSyntax(model, reader), [model, reader]);
}
