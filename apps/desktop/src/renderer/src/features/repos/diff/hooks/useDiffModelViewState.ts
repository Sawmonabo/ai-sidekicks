// A file choice belongs to a comparison visit. Gap positions belong to the particular
// model whose file and hunk ordinals they address.

import { useCallback, useLayoutEffect } from "react";

import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { DiffModel } from "../model.js";
import type { ReviewAnnotations } from "../review.js";
import { expandGap, type DiffGapExpansion } from "../rows/model.js";

/** The selected file and the context that is visible around each change. */
export interface DiffModelViewState {
  /** A manual choice replaces any prior request to jump to a particular line or file. */
  readonly review: ReviewAnnotations | undefined;
  readonly selectedFilePath: string | undefined;
  readonly expansion: DiffGapExpansion;
  /** Narrow the rows to one file, or to the whole change set with `undefined`. */
  selectFilePath(path: string | undefined): void;
  /** Reveal one more band of one gap's hidden context. */
  expandGapAt(fileIndex: number, hunkIndex: number): void;
}

/** Select the linked file on the first render. A refresh retains an explicit list choice. */
export function useDiffModelViewState(
  diff: DiffModel,
  opening: ReviewAnnotations | undefined,
): DiffModelViewState {
  const { value: choice, publish: choose } = useSubjectScopedState<
    { readonly path: string | undefined } | undefined
  >(
    opening?.target ?? opening?.session.session ?? diff,
    opening && JSON.stringify([opening.comparison, opening.fileVisit, diff.checkout]),
    () => undefined,
  );
  const review =
    choice && opening ? { ...opening, filePath: undefined, target: undefined } : opening;
  const path = choice ? choice.path : (review?.target?.path ?? review?.filePath);
  const selectedFilePath = path && diff.files.some((file) => file.path === path) ? path : undefined;
  const selectFilePath = useCallback((path: string | undefined) => choose({ path }), [choose]);
  useLayoutEffect(() => {
    // If the chosen change disappeared, stay on All files even if the name returns.
    if (choice?.path && !selectedFilePath) selectFilePath(undefined);
  }, [choice, selectedFilePath, selectFilePath]);

  const { value: expansion, publish: reveal } = useSubjectScopedState<DiffGapExpansion>(
    diff,
    undefined,
    () => new Map(),
  );
  const expandGapAt = useCallback(
    (fileIndex: number, hunkIndex: number) => {
      const available = diff.files[fileIndex]?.hunks[hunkIndex]?.precedingContext.length ?? 0;
      reveal((previous) => expandGap(previous, fileIndex, hunkIndex, available));
    },
    [diff, reveal],
  );

  return { review, selectedFilePath, expansion, selectFilePath, expandGapAt };
}
