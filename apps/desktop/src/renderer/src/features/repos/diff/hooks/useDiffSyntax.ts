import { useContext, useMemo } from "react";
import { TranscriptBodyViewportContext } from "#renderer/components/TranscriptBodyViewport/context.js";
import { useCodeSpanReader } from "#renderer/services/highlight/hooks/useCodeSpanReader.js";
import type { DiffModel } from "../model.js";
import { DiffSyntax } from "../syntax.js";

/** Keep a model's visible syntax reads across scrolling, split changes and gap expansion. */
export function useDiffSyntax(model: DiffModel): DiffSyntax {
  const reader = useCodeSpanReader();
  const viewport = useContext(TranscriptBodyViewportContext);
  return useMemo(() => new DiffSyntax(model, reader, viewport), [model, reader, viewport]);
}
