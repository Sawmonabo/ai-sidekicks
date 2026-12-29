import { useCallback, useLayoutEffect, useMemo } from "react";

import { HeldValueKey, type HeldValues } from "#renderer/store/session/held-values.js";
import type { TranscriptWindowModel } from "../../window/transcript-window.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import {
  RunCallWindows,
  type RunWindowEdge,
  type RunWindowMeasure,
} from "../../runs/call-window.js";
import { type RunGroup } from "../../runs/groups.js";
import { TranscriptFoldState, type RowFolds } from "../fold-state.js";

/** What one session's reader folded and opened, and the acts that fold and open. */
export interface TranscriptFolds extends RowFolds {
  readonly cardFolds: HeldValues;
  /** Apply the same choices when measuring or copying rows outside the loaded window. */
  readonly foldsForHistory: (model: TranscriptWindowModel) => RowFolds;
  /** Fold an open run group, or open a folded one. */
  readonly toggleRunGroup: (runGroupKey: string) => void;
  /** Open one run group, if it is folded. */
  readonly openRunGroup: (runGroupKey: string) => void;
  /** Fold every run group named. */
  readonly foldEveryRunGroup: (runGroupKeys: readonly string[]) => void;
  /** Open every run group named. */
  readonly unfoldEveryRunGroup: (runGroupKeys: readonly string[]) => void;
  /** Fold an open call, or open a folded one. */
  readonly toggleCall: (rowId: string) => void;
  /** The calls whose output was opened whole, by row id; every other output is cut. */
  readonly openedOutputRowIds: ReadonlySet<string>;
  /** Draw one call's output whole. */
  readonly openOutput: (rowId: string) => void;
  /** Show the whole reasoning or return to its newest lines. */
  readonly toggleOutput: (rowId: string) => void;
  /** The system messages whose summary was opened, by row id; every other one is closed. */
  readonly openedSummaryRowIds: ReadonlySet<string>;
  /** Open a system message's summary, or close an open one. */
  readonly toggleSummary: (rowId: string | readonly string[]) => void;
  /** The windows of the session's long runs. The same object for the session's lifetime. */
  readonly runCallWindows: RunCallWindows;
  /** How many times a reader moved a run's window: a new number repaints. */
  readonly runWindowMoveCount: number;
  /** Open the next stretch of a long run beyond `edge`, measured by `measure`. */
  readonly openRunStretch: (
    runGroup: RunGroup,
    edge: RunWindowEdge,
    measure: RunWindowMeasure,
  ) => void;
  /**
   * Move a long run's window onto one of its drawn rows, if it stops short of it, and fold again
   * either way: asked for a row the fold hides.
   */
  readonly openRunStretchAt: (runGroup: RunGroup, rowId: string, measure: RunWindowMeasure) => void;
  /**
   * Hold the newest calls again in each long run's window that stops short of its newest call:
   * asked once the reader pins the follow again.
   */
  readonly returnRunWindowsToNewestCalls: () => void;
}

/** A visit remembers what it showed live. A session remembers the reader's choices. */
export function useTranscriptFolds(
  kept: HeldValues,
  model: TranscriptWindowModel,
  reachesTail: boolean,
): TranscriptFolds {
  const foldState = useSubjectScopedState(
    kept,
    undefined,
    () => new TranscriptFoldState(kept),
  ).value;
  const { value: revision, publish: revise } = useSubjectScopedState(kept, undefined, () => 0);
  const rows = useMemo(
    () => foldState.read(model, reachesTail),
    [foldState, model, reachesTail, revision],
  );
  useLayoutEffect(() => foldState.commit(model, rows), [foldState, model, rows]);
  const foldsForHistory = useCallback(
    (history: TranscriptWindowModel) => foldState.read(history),
    [foldState, revision],
  );
  const openedOutputRowIdsState = useSubjectScopedState<ReadonlySet<string>>(
    kept,
    undefined,
    () => new Set(foldState.openedOutputRowIds),
  );
  const openedSummaryRowIdsState = useSubjectScopedState<ReadonlySet<string>>(
    kept,
    undefined,
    () => new Set(foldState.openedSummaryRowIds),
  );
  const runCallWindows = useSubjectScopedState(kept, undefined, () =>
    kept.valueOf(RUN_WINDOWS, () => new RunCallWindows()),
  ).value;
  const runWindowMoveCountState = useSubjectScopedState(kept, undefined, () => 0);
  const { foldedRunGroupKeys, foldedCallRowIds } = rows;
  const setGroups = useCallback(
    (keys: readonly string[], folded: boolean) => {
      foldState.setGroups(keys, folded);
      revise((value) => value + 1);
    },
    [foldState, revise],
  );
  const toggleRunGroup = useCallback(
    (key: string) => setGroups([key], !foldedRunGroupKeys.has(key)),
    [foldedRunGroupKeys, setGroups],
  );
  const openRunGroup = useCallback(
    (key: string) => {
      if (foldedRunGroupKeys.has(key)) setGroups([key], false);
    },
    [foldedRunGroupKeys, setGroups],
  );
  const foldEveryRunGroup = useCallback(
    (keys: readonly string[]) => setGroups(keys, true),
    [setGroups],
  );
  const unfoldEveryRunGroup = useCallback(
    (keys: readonly string[]) => setGroups(keys, false),
    [setGroups],
  );
  const toggleCall = useCallback(
    (rowId: string) => {
      foldState.toggleCall(rowId);
      revise((value) => value + 1);
    },
    [foldState, revise],
  );
  const publishOpenedOutputRowIds = openedOutputRowIdsState.publish;
  const openOutput = useCallback(
    (rowId: string) => {
      if (foldState.openOutput(rowId)) {
        publishOpenedOutputRowIds(new Set(foldState.openedOutputRowIds));
      }
    },
    [foldState, publishOpenedOutputRowIds],
  );
  const toggleOutput = useCallback(
    (rowId: string) => {
      foldState.toggleOutput(rowId);
      publishOpenedOutputRowIds(new Set(foldState.openedOutputRowIds));
    },
    [foldState, publishOpenedOutputRowIds],
  );
  const publishOpenedSummaryRowIds = openedSummaryRowIdsState.publish;
  const toggleSummary = useCallback(
    (rowId: string | readonly string[]) => {
      for (const key of typeof rowId === "string" ? [rowId] : rowId) foldState.toggleSummary(key);
      publishOpenedSummaryRowIds(new Set(foldState.openedSummaryRowIds));
    },
    [foldState, publishOpenedSummaryRowIds],
  );

  const publishRunWindowMoveCount = runWindowMoveCountState.publish;
  const runWindowMoveCount = runWindowMoveCountState.value;
  const openRunStretch = useCallback(
    (runGroup: RunGroup, edge: RunWindowEdge, measure: RunWindowMeasure) => {
      runCallWindows.openStretch(runGroup, edge, measure);
      // From the count held, so a second press before the repaint still counts.
      publishRunWindowMoveCount((moveCount) => moveCount + 1);
    },
    [runCallWindows, publishRunWindowMoveCount],
  );
  const openRunStretchAt = useCallback(
    (runGroup: RunGroup, rowId: string, measure: RunWindowMeasure) => {
      runCallWindows.openStretchAt(runGroup, rowId, measure);
      // Counted even where the window already held the row: the fold that hid it read the
      // window as it stood then, and a new count folds again over the window as it stands now.
      publishRunWindowMoveCount((moveCount) => moveCount + 1);
    },
    [runCallWindows, publishRunWindowMoveCount],
  );
  const returnRunWindowsToNewestCalls = useCallback(() => {
    if (runCallWindows.returnToNewestCalls()) {
      publishRunWindowMoveCount((moveCount) => moveCount + 1);
    }
  }, [runCallWindows, publishRunWindowMoveCount]);

  const openedOutputRowIds = openedOutputRowIdsState.value;
  const openedSummaryRowIds = openedSummaryRowIdsState.value;
  return useMemo(
    () => ({
      cardFolds: foldState.cardFolds,
      foldedRunGroupKeys,
      foldedCallRowIds,
      foldsForHistory,
      toggleRunGroup,
      openRunGroup,
      foldEveryRunGroup,
      unfoldEveryRunGroup,
      toggleCall,
      openedOutputRowIds,
      openOutput,
      toggleOutput,
      openedSummaryRowIds,
      toggleSummary,
      runCallWindows,
      runWindowMoveCount,
      openRunStretch,
      openRunStretchAt,
      returnRunWindowsToNewestCalls,
    }),
    [
      foldState,
      foldedRunGroupKeys,
      foldedCallRowIds,
      foldsForHistory,
      toggleRunGroup,
      openRunGroup,
      foldEveryRunGroup,
      unfoldEveryRunGroup,
      toggleCall,
      openedOutputRowIds,
      openOutput,
      toggleOutput,
      openedSummaryRowIds,
      toggleSummary,
      runCallWindows,
      runWindowMoveCount,
      openRunStretch,
      openRunStretchAt,
      returnRunWindowsToNewestCalls,
    ],
  );
}

const RUN_WINDOWS = new HeldValueKey<RunCallWindows>();
