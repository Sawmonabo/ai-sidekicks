import { createElement, Fragment, useCallback, useMemo } from "react";

import { formatDate } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";

import { type TranscriptViewportProps } from "../../viewport/components/TranscriptViewport.js";
import { type ViewportRow } from "../../viewport/snapshot.js";
import { type TranscriptWindowModel } from "../../window/transcript-window.js";
import {
  TranscriptRowDispatch,
  type TranscriptRowDispatchOptions,
} from "../components/TranscriptRowDispatch.js";

/**
 * Share one renderer for the structural window. A proven text continuation gets a renderer
 * over its own fresh window, keeping every other mounted row and its day stamp untouched.
 */
export function useTranscriptRowRenderer(
  options: TranscriptRowDispatchOptions,
  continuedRowId: string | undefined,
  latest: TranscriptWindowModel,
): Pick<TranscriptViewportProps, "renderRow" | "continuedRow"> {
  const {
    transcriptWindow,
    changingRowIds,
    foldedRunGroupKeys,
    foldedCallRowIds,
    openedOutputRowIds,
    openedSummaryRowIds,
    toggleRunGroup,
    toggleSummary,
    runCallWindows,
    openRunStretch,
    renderTranscriptRow,
    renderDispatch,
  } = options;
  const locale = useClockLocale();
  const { viewportRows } = transcriptWindow;
  const previousKey = useMemo(() => {
    const previous = new Map<string, string>();
    let last: string | undefined;
    for (const row of viewportRows) {
      if (last !== undefined) previous.set(row.key, last);
      last = row.key;
    }
    return previous;
  }, [viewportRows]);
  const renderRow = useCallback(
    (row: ViewportRow, model = transcriptWindow) => {
      const body = createElement(TranscriptRowDispatch, {
        row,
        transcriptWindow: model,
        changingRowIds,
        foldedRunGroupKeys,
        foldedCallRowIds,
        openedOutputRowIds,
        openedSummaryRowIds,
        toggleRunGroup,
        toggleSummary,
        runCallWindows,
        openRunStretch,
        renderTranscriptRow,
        renderDispatch,
      });
      const before = previousKey.get(row.key);
      if (before === undefined) return body;
      const stamp = (key: string): string | undefined => {
        const first = transcriptWindow.runGroupByHeaderKey.get(key)?.rowIds[0];
        const timestamp = transcriptWindow.rowsByKey.get(first ?? key)?.timestamp;
        return timestamp === undefined ? undefined : formatDate(timestamp, locale);
      };
      const day = stamp(row.key);
      const previous = stamp(before);
      if (day === undefined || previous === undefined || day === previous) return body;
      return createElement(
        Fragment,
        null,
        createElement("div", { className: "meridian-transcript-viewport__day" }, day),
        body,
      );
    },
    [
      previousKey,
      locale,
      transcriptWindow,
      changingRowIds,
      foldedRunGroupKeys,
      foldedCallRowIds,
      openedOutputRowIds,
      openedSummaryRowIds,
      renderTranscriptRow,
      renderDispatch,
      toggleRunGroup,
      toggleSummary,
      runCallWindows,
      openRunStretch,
    ],
  );
  const continuedRow = useMemo(
    () =>
      continuedRowId === undefined
        ? undefined
        : { key: continuedRowId, render: (row: ViewportRow) => renderRow(row, latest) },
    [continuedRowId, renderRow, latest],
  );
  return { renderRow, continuedRow };
}
