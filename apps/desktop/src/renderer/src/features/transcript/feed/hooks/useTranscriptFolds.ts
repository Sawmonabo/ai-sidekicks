import { useCallback, useMemo } from "react";

import { HeldValueKey, type HeldValues } from "#renderer/store/session/held-values.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import {
  RunCallWindows,
  type RunWindowEdge,
  type RunWindowMeasure,
} from "../../runs/call-window.js";
import { type RunGroup } from "../../runs/groups.js";
import { TranscriptFoldState } from "../fold-state.js";

/** What one session's reader folded and opened, and the acts that fold and open. */
export interface TranscriptFolds {
  readonly cardFolds: HeldValues;
  /** The run groups folded, by key; every other group is open. */
  readonly foldedRunGroupKeys: ReadonlySet<string>;
  /** The calls folded, by row id; every other call with a body is open. */
  readonly foldedCallRowIds: ReadonlySet<string>;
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

/**
 * Hold one session's folds and long-run windows. `TranscriptFoldState` owns the folds and
 * `RunCallWindows` the windows; this hook publishes copies of the four fold sets, and a count of
 * the window moves, so a press repaints. A child keeps both across visits to the pane list.
 */
export function useTranscriptFolds(kept?: HeldValues): TranscriptFolds {
  const bridge = usePlatformBridge();
  const held = useSubjectScopedState(
    bridge,
    undefined,
    () => kept?.valueOf(CHILD_FOLDS, () => new TranscriptFoldState()) ?? new TranscriptFoldState(),
  );
  const foldedRunGroupKeysState = useSubjectScopedState<ReadonlySet<string>>(
    bridge,
    undefined,
    () => new Set(held.value.foldedRunGroupKeys),
  );
  const foldedCallRowIdsState = useSubjectScopedState<ReadonlySet<string>>(
    bridge,
    undefined,
    () => new Set(held.value.foldedCallRowIds),
  );
  const openedOutputRowIdsState = useSubjectScopedState<ReadonlySet<string>>(
    bridge,
    undefined,
    () => new Set(held.value.openedOutputRowIds),
  );
  const openedSummaryRowIdsState = useSubjectScopedState<ReadonlySet<string>>(
    bridge,
    undefined,
    () => new Set(held.value.openedSummaryRowIds),
  );
  const runCallWindows = useSubjectScopedState(
    bridge,
    undefined,
    () => kept?.valueOf(CHILD_WINDOWS, () => new RunCallWindows()) ?? new RunCallWindows(),
  ).value;
  const runWindowMoveCountState = useSubjectScopedState(bridge, undefined, () => 0);
  const foldState = held.value;
  const publishFoldedRunGroupKeys = foldedRunGroupKeysState.publish;
  const publishFoldedCallRowIds = foldedCallRowIdsState.publish;
  const publishRunGroups = useCallback(() => {
    publishFoldedRunGroupKeys(new Set(foldState.foldedRunGroupKeys));
  }, [foldState, publishFoldedRunGroupKeys]);

  const toggleRunGroup = useCallback(
    (runGroupKey: string) => {
      foldState.toggleRunGroup(runGroupKey);
      publishRunGroups();
    },
    [foldState, publishRunGroups],
  );
  const openRunGroup = useCallback(
    (runGroupKey: string) => {
      if (foldState.openRunGroup(runGroupKey)) {
        publishRunGroups();
      }
    },
    [foldState, publishRunGroups],
  );
  const foldEveryRunGroup = useCallback(
    (runGroupKeys: readonly string[]) => {
      if (foldState.foldRunGroups(runGroupKeys)) {
        publishRunGroups();
      }
    },
    [foldState, publishRunGroups],
  );
  const unfoldEveryRunGroup = useCallback(
    (runGroupKeys: readonly string[]) => {
      if (foldState.unfoldRunGroups(runGroupKeys)) {
        publishRunGroups();
      }
    },
    [foldState, publishRunGroups],
  );
  const toggleCall = useCallback(
    (rowId: string) => {
      foldState.toggleCall(rowId);
      publishFoldedCallRowIds(new Set(foldState.foldedCallRowIds));
    },
    [foldState, publishFoldedCallRowIds],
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

  const foldedRunGroupKeys = foldedRunGroupKeysState.value;
  const foldedCallRowIds = foldedCallRowIdsState.value;
  const openedOutputRowIds = openedOutputRowIdsState.value;
  const openedSummaryRowIds = openedSummaryRowIdsState.value;
  return useMemo(
    () => ({
      cardFolds: foldState.cardFolds,
      foldedRunGroupKeys,
      foldedCallRowIds,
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

const CHILD_FOLDS = new HeldValueKey<TranscriptFoldState>();
const CHILD_WINDOWS = new HeldValueKey<RunCallWindows>();
