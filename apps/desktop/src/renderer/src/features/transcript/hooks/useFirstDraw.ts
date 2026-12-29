// The first rows lay out hidden, which asks for every face their scripts need. Where only
// a band of the log fits, markdown typesetting and the measurements it changes can also
// move that band. Let both settle under one deadline that starts with the first read.

import { useLayoutEffect, useMemo, useState } from "react";

import {
  diagnosticStampAt,
  windowDiagnosticCapture,
} from "#renderer/lib/diagnostic-capture/capture.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { mayResolveDispatch } from "../dispatches/launches.js";
import { type FontLoadingDocument } from "#renderer/lib/font-loading-document.js";
import type { TranscriptFeedWindows } from "../feed/hooks/useTranscriptFeedWindows.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";

/**
 * How long the rows wait for their faces, in milliseconds: the block period the font specification
 * recommends for `font-display: block`, which the faces declare. Past it the engine draws the
 * fallback anyway, so waiting longer would only hold rows back.
 */
export const TYPEFACE_WAIT_MS = 3000;

/**
 * A short log can show the instant the faces settle. A windowed log waits for its drawn
 * layout to stay put across a paint. Neither a stalled row nor a missing face can hold the
 * first draw past the fallback, and no later arrival hides the log again.
 */
export function useFirstDraw(windows: TranscriptFeedWindows): boolean {
  const { viewport, firstReadSettled, frameScheduler, unfurledWindow } = windows;
  const { readDrawnLayout } = viewport;
  const rowCount = windows.transcriptWindow.viewportRows.length;
  const [isSettled, setIsSettled] = useState(false);
  const history = windows.history?.state;
  // The first link read can replace a launch's raw arguments with its child. Only a log
  // carrying dispatch evidence waits, and a refused read leaves the original tool visible.
  const awaitingDispatches = useMemo(() => {
    if (isSettled || !windows.childLinksPending) return false;
    if (unfurledWindow.childRunEntryByRowId.size > 0 || unfurledWindow.handoffEntryByRowId.size > 0)
      return true;
    if (!history) return false;
    const missingEarlier = history.earlier.hasMore || history.inside.hasMore;
    return (
      (missingEarlier || history.later.hasMore) &&
      mayResolveDispatch(unfurledWindow.rows, missingEarlier)
    );
  }, [isSettled, windows.childLinksPending, unfurledWindow, history]);
  const committed =
    firstReadSettled &&
    !awaitingDispatches &&
    (rowCount === 0 || viewport.virtualItems.length > 0) &&
    !windows.holdsRowJoiningView();
  const fits = rowCount <= viewport.virtualItems.length;
  const ownerWindow = useOwnerWindow();
  const clock = useClock();
  const fontLoadingDocument: FontLoadingDocument = ownerWindow.document;
  const fonts = fontLoadingDocument.fonts;

  useLayoutEffect(() => {
    if (isSettled || !firstReadSettled) return;
    const bound = clock.scheduleTimeout(() => {
      if (fonts?.status === "loading") {
        windowDiagnosticCapture.record({
          at: diagnosticStampAt(clock),
          severity: "warning",
          source: "transcript/typefaces",
          kind: "typefaces-still-loading",
          detail: `The faces were still loading after ${String(TYPEFACE_WAIT_MS)} ms; the rows drew in the fallback.`,
        });
      }
      setIsSettled(true);
    }, TYPEFACE_WAIT_MS);
    return () => clock.cancel(bound);
  }, [isSettled, firstReadSettled, clock, fonts]);

  useLayoutEffect(() => {
    if (isSettled || !committed) return;
    let waiting = true;
    const afterFaces = (): void => {
      if (!waiting) return;
      if (fits) {
        setIsSettled(true);
        return;
      }
      // Compare successive scheduled frames, not the layout inside this commit: the first
      // ResizeObserver batch can land after the first frame callback.
      let previous: ReturnType<typeof readDrawnLayout> | undefined;
      const checkLayout = (): void => {
        if (!waiting) return;
        const layout = readDrawnLayout();
        if (layout.length > 0 && previous === layout) {
          setIsSettled(true);
          return;
        }
        previous = layout;
        frameScheduler.scheduleRevealWork("first-draw", checkLayout);
      };
      frameScheduler.scheduleRevealWork("first-draw", checkLayout);
    };
    if (fonts) ownerWindow.document.documentElement.getBoundingClientRect();
    if (!fonts || fonts.status === "loaded") afterFaces();
    else void fonts.ready.then(afterFaces);
    return () => {
      waiting = false;
      frameScheduler.cancel("reveal-work", "first-draw");
    };
  }, [isSettled, committed, fits, frameScheduler, readDrawnLayout, fonts, ownerWindow]);
  return isSettled;
}
