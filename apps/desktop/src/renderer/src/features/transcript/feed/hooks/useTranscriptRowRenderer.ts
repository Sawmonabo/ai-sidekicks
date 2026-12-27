import { createElement, Fragment, useCallback, useMemo } from "react";

import { formatDate } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";

import { type ViewportRowRenderer } from "../../viewport/components/VirtualRow.js";
import { type ViewportRow } from "../../viewport/snapshot.js";
import {
  TranscriptRowDispatch,
  type TranscriptRowDispatchOptions,
} from "../components/TranscriptRowDispatch.js";

/**
 * Build the feed's row renderer. Its identity moves whenever the window does, deliberately: the
 * window is what a row's body is looked up in, so a callback pinned across a changed window
 * would hand the viewport a lookup that could not see the change.
 */
export function useTranscriptRowRenderer(
  options: TranscriptRowDispatchOptions,
): ViewportRowRenderer {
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
  return useCallback(
    (row: ViewportRow) => {
      const body = createElement(TranscriptRowDispatch, {
        row,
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
}
