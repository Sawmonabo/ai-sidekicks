// Every window this feed derives, in the one order they may be derived in: the unfurled
// projection, the run-group fold, the rows the feed draws anything for, and of those the rows that
// draw whole, which the viewport holds a window of. The waiting rows join the unfurled window and
// the fold's after the log's own rows, so neither the derivation nor the fold reads them. Neither
// the fold nor the drawn-row stage keeps the rows it takes out, so find, which reads every row the
// window holds, reads the unfurled window, and its step opens what hides a row. The one viewport
// binding, reveal engine and history reader are minted here, since the reader is asked by the
// viewport and measured in it.

import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";

import { markdownWorker } from "#renderer/components/Markdown/worker/connection.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { transcriptWindowDiagnostics } from "#renderer/lib/transcript-window-diagnostics.js";
import { type Clock } from "#renderer/lib/clock.js";
import type { AnimationFrameScheduler } from "../../animation-frame-scheduler.js";
import { useAnimationFrameScheduler } from "../../hooks/useAnimationFrameScheduler.js";
import { useReveal, type RevealBinding } from "../../reveal/hooks/useReveal.js";
import {
  useTranscriptViewport,
  type TranscriptViewportBinding,
} from "../../viewport/hooks/useTranscriptViewport.js";
import { type MessageReadBack } from "../../viewport/landing.js";
import { useDuplicateRowKeyCapture } from "../../viewport/hooks/useDuplicateRowKeyCapture.js";
import { useTranscriptFirstReadSettled } from "../../window/hooks/useTranscriptFirstReadSettled.js";
import { useTranscriptProjection } from "../../window/hooks/useTranscriptProjection.js";
import { ChangingRowIndex } from "../../window/changing-rows.js";
import { WaitingTailJoin } from "../../window/waiting-tail.js";
import { type RowSourceWindows } from "../../window/row-sources.js";
import type { ConversationCopyHistory } from "../../copy/hooks/useConversationCopy.js";
import type { RowSelection } from "../../viewport/selection/record.js";
import {
  deriveTranscriptWindow,
  type TranscriptWindowModel,
} from "../../window/transcript-window.js";
import {
  type ProjectedSessionEvent,
  type ProjectedTranscriptRow,
} from "#renderer/store/session/entities/vocabulary.js";
import { type SessionStore } from "#renderer/store/session/store.js";
import { useHistoryLookAhead } from "../../history/hooks/useHistoryLookAhead.js";
import { useReleaseOutsideWindow } from "../../history/hooks/useReleaseOutsideWindow.js";
import { useOpenRunStretch } from "./useOpenRunStretch.js";
import { useStretchMeasure } from "../../history/hooks/useStretchMeasure.js";
import {
  useTranscriptHistory,
  type TranscriptHistory,
} from "../../history/hooks/useTranscriptHistory.js";
import { type TranscriptPageRead } from "#renderer/services/daemon/transcript/page.js";
import { fileReadOf, readDisclosureKey } from "../../runs/read-stretches.js";
import { foldDrawnSummaries } from "../disclosures.js";
import { DrawnRowFilter, isDrawnRow, withContinuedText } from "../drawn-rows.js";
import {
  RenderedRowDrawing,
  runWindowMeasureOf,
  type RowDrawing,
  type RunWindowEstimates,
} from "../row-height-inputs.js";
import { RunGroupFold, runGroupFoldingAway, type RunWindowInputs } from "../run-group-fold.js";
import {
  runWindowEdgeKeysAmong,
  runWindowEdgesAmong,
  type RunWindowEdge,
  type RunWindowMeasure,
} from "../../runs/call-window.js";
import { type RunGroup } from "../../runs/groups.js";
import { type PlacedQueue, type WaitingRow } from "../../queue/placement.js";
import { useFoldedRunGroups } from "./useFoldedRunGroups.js";
import { useDrawnRows } from "./useDrawnRows.js";
import { usePreparedRows } from "./usePreparedRows.js";
import { classifyTranscriptRow } from "../../rows/kind.js";
import { PreparedBodies } from "../../rows/prepared-bodies.js";
import { DrawnWindowSources } from "#renderer/components/TranscriptBodyViewport/drawn-window-sources.js";
import { OffListTables } from "../../rows/markdown/table-window/off-list.js";
import { type TranscriptRowRenderer } from "../../rows/renderer.js";
import { useReadingPlace } from "../../viewport/hooks/useReadingPlace.js";
import { useMessageAnchorRowKey } from "./useMessageAnchorRowKey.js";
import { useTranscriptFolds, type TranscriptFolds } from "./useTranscriptFolds.js";

/** What the window chain is derived from: the session's store and the frame's clock. */
export interface TranscriptFeedWindowsInputs {
  readonly uiStateStore?: UiStateStore | undefined;
  readonly sessionStore: SessionStore;
  readonly child?: ChildRunLink | undefined;
  readonly hasLaterChildPage?: boolean | undefined;
  readonly parentStore?: SessionStore | undefined;
  /** The frame scheduler's clock, minted once by the mount that holds this chain. */
  readonly clock: Clock;
  /** The event cursor of the message a link opened the session at, or `undefined` for none. */
  readonly messageAnchorCursor: string | undefined;
  readonly messageVisit?: object | undefined;
  /**
   * The `transcript.read` the history past the store's window is read with. A composition with
   * none offers no history, and the store keeps every row it was given.
   */
  readonly readTranscriptPage: TranscriptPageRead | undefined;
  /** The registered row renderer's answer to whether it draws anything for a row. */
  readonly drawsBody: TranscriptRowRenderer["drawsBody"];
  /** The registered row renderer's start of what a row's first frame waits on. */
  readonly prepareRow: TranscriptRowRenderer["prepareRow"];
  /** The session's queue as its reading stands, whose waiting messages are the last rows. */
  readonly queueItems: PlacedQueue["items"];
  /** Each item a retry of the queue reading queued, to the item it sent again. */
  readonly retriedItemFrom: PlacedQueue["retriedItemFrom"];
}

/** The chain's windows, unfolded and as the feed draws them, with what the feed does over them. */
export interface TranscriptFeedWindows {
  readonly firstReadSettled: boolean;
  readonly frameScheduler: AnimationFrameScheduler;
  /** Calls and questions that have not settled, independent of text reveal. */
  readonly changingRowIds: ReadonlySet<string>;
  readonly childLinks: readonly ChildRunLink[];
  readonly childLinksPending: boolean;
  readonly dispatches: ReadonlyMap<string, readonly string[]>;
  readonly handBackLabels: ReadonlyMap<string, string>;
  /** What this session's reader folded, and the acts that fold and open. */
  readonly folds: TranscriptFolds;
  /** Every member row of every run group, before any fold, and the waiting rows after them. */
  readonly unfurledWindow: TranscriptWindowModel;
  /** The rows waiting for the agent to take them, by key: the window's last rows. */
  readonly waitingRowByKey: ReadonlyMap<string, WaitingRow>;
  /**
   * The last model window: folded by run group, its lists holding only rows the feed draws and
   * only once each draws whole.
   */
  readonly transcriptWindow: TranscriptWindowModel;
  /** The renderer shared by every key except the growing row can keep this snapshot. */
  readonly renderWindow: TranscriptWindowModel;
  readonly continuedRowId: string | undefined;
  readonly reveal: RevealBinding;
  readonly viewport: TranscriptViewportBinding;
  /** The long tables of rows not yet listed, measured off the list at the listed rows' width. */
  readonly offListTables: OffListTables;
  /** What the feed's windows draw from, which a copy reads their undrawn items from. */
  readonly drawnWindowSources: DrawnWindowSources;
  /** The command outputs of the rows within the drawn band's reach, parsed before each is drawn. */
  readonly preparedBodies: PreparedBodies;
  /**
   * Runs a press on a call's chevron: a fold at once, and an opening once the call's output is
   * parsed whole, so it opens formatted.
   */
  readonly toggleCall: (rowId: string, press: () => void) => void;
  /**
   * Whether a row held out until its first frame's work lands would join the rows drawn: the
   * feed's first frame waits until none would.
   */
  readonly holdsRowJoiningView: () => boolean;
  readonly rowKeyByEventId: ReadonlyMap<string, string>;
  /** The history past the store's window, or `undefined` for a composition with no read. */
  readonly history: TranscriptHistory | undefined;
  /** How reading back toward a linked message the log lacks stands, or `undefined` for none. */
  readonly messageReadBack: MessageReadBack | undefined;
  /** Open the next stretch of a long run beyond `edge`, measured as the fold measures it. */
  readonly openRunStretch: (runGroup: RunGroup, edge: RunWindowEdge) => void;
  /**
   * Open what hides a row of the unfolded window: its folded run group, and its long run's window
   * where that stops short of it. Answers whether the row was hidden, so a landing on it waits for
   * the render that draws it.
   */
  readonly unfoldRow: (rowId: string) => boolean;
  /**
   * The windows over `events`: unfolded, and as the feed would draw them, folded and cut as the
   * reader's runs stand now, without moving them. A copy reads the rows the store let go through
   * them, a run's cut rows from the unfolded one.
   */
  readonly deriveRowSourceWindows: ConversationCopyHistory["deriveRowSourceWindows"];
}

/** Derive every window this feed draws from, in the one order they may be derived in. */
export function useTranscriptFeedWindows(
  inputs: TranscriptFeedWindowsInputs,
): TranscriptFeedWindows {
  // The one reading of the first read: the feed draws its loading line until it lands and the
  // viewport, empty sentence included, after.
  const firstReadSettled = useTranscriptFirstReadSettled(inputs.sessionStore);
  // What a person folded is a fact about who is reading, so it is held here and handed to the
  // derivation rather than folded into it.
  const childValues = inputs.child === undefined ? undefined : inputs.sessionStore.heldValues;
  const {
    logWindow,
    structureWindow,
    continuation,
    childLinks,
    childLinksPending,
    dispatchScope,
    waitingTail,
    handBackLabels,
    waitingRowByKey,
    rowKeyByEventId,
    runEntities,
    deriveHeldWindow,
    placeSentMessages,
    messageContext,
  } = useTranscriptProjection(
    inputs.sessionStore,
    inputs.queueItems,
    inputs.retriedItemFrom,
    inputs.child,
    inputs.parentStore,
  );
  const history = useTranscriptHistory(inputs.sessionStore, inputs.readTranscriptPage);
  const folds = useTranscriptFolds(
    inputs.sessionStore.heldValues,
    structureWindow,
    !inputs.hasLaterChildPage && !history?.state.later.hasMore,
  );
  const [waitingTailJoin] = useState(() => new WaitingTailJoin());
  const unfurledWindow = useMemo(
    () => waitingTailJoin.join(logWindow, waitingTail),
    [waitingTailJoin, logWindow, waitingTail],
  );
  // A long run's window is cut in the viewport's estimates, but the fold runs before the viewport
  // is minted, so they arrive from the layout effect below. Until then every call reads zero
  // high and a window holds one call; the fold cuts it again once they land, which is before any
  // frame paints, and the first rows stay hidden until their faces settle besides.
  // The calls a reader folded and the outputs and summaries they opened are read when the fold
  // runs, so a press on a call re-folds nothing.
  const [runWindowEstimates, setRunWindowEstimates] =
    useState<
      Omit<RunWindowEstimates, "foldedCallRowIds" | "openedOutputRowIds" | "openedSummaryRowIds">
    >();
  const committedFoldedCallRowIds = useLatestRef(folds.foldedCallRowIds);
  const committedOpenedOutputRowIds = useLatestRef(folds.openedOutputRowIds);
  const committedOpenedSummaryRowIds = useLatestRef(folds.openedSummaryRowIds);
  const { runCallWindows, runWindowMoveCount } = folds;
  const runWindowInputs = useMemo<RunWindowInputs>(
    () => ({
      windows: runCallWindows,
      measureOf: (model) =>
        runWindowEstimates === undefined
          ? UNMEASURED_RUN_WINDOW
          : runWindowMeasureOf(model, {
              ...runWindowEstimates,
              foldedCallRowIds: committedFoldedCallRowIds.current,
              openedOutputRowIds: committedOpenedOutputRowIds.current,
              openedSummaryRowIds: committedOpenedSummaryRowIds.current,
            }),
      moveCount: runWindowMoveCount,
    }),
    [
      runCallWindows,
      runWindowEstimates,
      committedFoldedCallRowIds,
      committedOpenedOutputRowIds,
      committedOpenedSummaryRowIds,
      runWindowMoveCount,
    ],
  );
  const { dispatches } = structureWindow;
  const drawsBody = useMemo<TranscriptRowRenderer["drawsBody"]>(() => {
    const draw = inputs.drawsBody;
    return dispatches.size === 0 ? draw : (row) => dispatches.has(row.id) || draw(row);
  }, [dispatches, inputs.drawsBody]);
  // A newly visible body or a child creation row drawn in its own right needs a fresh fold.
  const continuedRow = continuation?.row;
  const summary = continuation?.summaryRowId;
  const foldInput =
    (continuedRow !== undefined &&
      drawsBody(continuedRow) !== drawsBody(structureWindow.rowsByKey.get(continuedRow.id)!)) ||
    (summary !== undefined &&
      (isDrawnRow(logWindow.rowsByKey.get(summary)!, logWindow.systemMessageByRowId, drawsBody) ||
        drawsBody(structureWindow.rowsByKey.get(summary)!)))
      ? logWindow
      : structureWindow;
  const foldedLogWindow = useFoldedRunGroups(
    foldInput,
    folds.foldedRunGroupKeys,
    runWindowInputs,
    inputs.sessionStore.sessionId,
  );
  const foldedWindow = useMemo(
    () => waitingTailJoin.join(foldedLogWindow, waitingTail),
    [waitingTailJoin, foldedLogWindow, waitingTail],
  );
  // A find's step and a link's landing open what hides their row before they land on it.
  const foldsOpenRunGroup = folds.openRunGroup;
  const foldsOpenRunStretchAt = folds.openRunStretchAt;
  const drawnStructure = useDrawnRows(
    foldedWindow,
    drawsBody,
    inputs.sessionStore.sessionId,
    folds.openedSummaryRowIds,
  );
  const drawnWindow = useMemo(
    () =>
      withContinuedText(
        drawnStructure,
        foldInput,
        unfurledWindow,
        foldInput === logWindow ? undefined : continuedRow,
      ),
    [drawnStructure, foldInput, unfurledWindow, logWindow, continuedRow],
  );
  const toggleSummary = folds.toggleSummary;
  const unfoldRow = useCallback(
    (rowId: string) => {
      const runGroup = runGroupFoldingAway(rowId, logWindow, foldedLogWindow);
      const hidden = drawnWindow.disclosures?.hidingKeyByRowId;
      const disclosure = hidden?.get(rowId) ?? (runGroup && hidden?.get(runGroup.key));
      const reveal: string[] = [];
      if (disclosure !== undefined) reveal.push(disclosure);
      const readKey =
        drawnWindow.reads?.hiddenByRowId.get(rowId) ??
        ((runGroup || disclosure) && fileReadOf(logWindow.rowsByKey.get(rowId))
          ? readDisclosureKey(rowId)
          : undefined);
      if (readKey !== undefined && !folds.openedSummaryRowIds.has(readKey)) reveal.push(readKey);
      if (reveal.length) toggleSummary(reveal);
      if (runGroup === undefined) return reveal.length > 0;
      foldsOpenRunGroup(runGroup.key);
      foldsOpenRunStretchAt(runGroup, rowId, runWindowInputs.measureOf(logWindow));
      return true;
    },
    [
      logWindow,
      foldedLogWindow,
      foldsOpenRunGroup,
      foldsOpenRunStretchAt,
      runWindowInputs,
      drawnWindow,
      folds.openedSummaryRowIds,
      toggleSummary,
    ],
  );
  // Over the unfurled window's system messages, which name the rows a fold hides as well.
  const drawsRow = useCallback(
    (row: ProjectedTranscriptRow) =>
      isDrawnRow(row, unfurledWindow.systemMessageByRowId, drawsBody),
    [unfurledWindow, drawsBody],
  );
  // The reveal engine is this feed's, minted once and disposed with it. The frame scheduler is
  // minted above both holders so one object orders the paint: the viewport's reactive writes and
  // eased glides run in its first phase and the reveal drain in its second, while a write the
  // reader's own scroll answers is placed at once.
  const frameScheduler = useAnimationFrameScheduler(inputs.clock);
  // A held row's long tables are laid out at the width the viewport's rows are, which it reads
  // once it is minted below.
  const readRowWidthPxRef = useRef<() => number | undefined>(readNoRowWidth);
  const ownerWindow = useOwnerWindow();
  const ownerDocument = ownerWindow.document;
  const stream = useMemo(
    () => ({
      sessionStore: inputs.sessionStore,
      ownerWindow,
      readWidthPx: () => readRowWidthPxRef.current(),
    }),
    [inputs.sessionStore, ownerWindow],
  );
  const reveal = useReveal({ frameScheduler, clock: inputs.clock, stream });
  const [offListTables] = useState(
    () => new OffListTables(ownerDocument, () => readRowWidthPxRef.current()),
  );
  const [drawnWindowSources] = useState(() => new DrawnWindowSources());
  const [preparedBodies] = useState(() => new PreparedBodies());
  // A row the log lets go takes its streaming tables' handed geometry with it.
  useEffect(() => {
    offListTables.streamingTables.retainRows(unfurledWindow.rowsByKey);
  }, [offListTables, unfurledWindow]);
  // After the reveal engine, whose live text a held reply is read through.
  const continuedRowId = drawnWindow === drawnStructure ? undefined : continuedRow?.id;
  const preparedRows = usePreparedRows(
    drawnWindow,
    inputs.prepareRow,
    reveal.channel,
    offListTables,
    preparedBodies,
    folds.foldedCallRowIds,
    inputs.sessionStore.sessionId,
    drawnStructure,
    continuedRowId,
  );
  const transcriptWindow = preparedRows.window;
  // The edge lines within the drawn band's reach, as the viewport last walked it: their calls the
  // store let go are read ahead, and kept while they stay within it.
  const edgeKeysInReach = useRef<ReadonlySet<string>>(new Set());
  const observePreparedRowReach = preparedRows.observeReach;
  const observeRowReach = useCallback(
    (rowKeys: ReadonlySet<string>, viewRowKeys: ReadonlySet<string>) => {
      observePreparedRowReach(rowKeys, viewRowKeys);
      edgeKeysInReach.current = runWindowEdgeKeysAmong(rowKeys);
    },
    [observePreparedRowReach],
  );
  const readEdgeKeysInReach = useCallback(() => edgeKeysInReach.current, []);
  // Resolved from the same windows the viewport is handed, so the landing reaches it on the
  // render that brings the row.
  const place = useReadingPlace(
    inputs.sessionStore,
    inputs.child === undefined ? inputs.uiStateStore : undefined,
    rowKeyByEventId,
    inputs.messageAnchorCursor !== undefined,
  );
  const saved = firstReadSettled ? place?.saved : undefined;
  const { landingRowKey, readBack } = useMessageAnchorRowKey({
    sessionStore: inputs.sessionStore,
    messageVisit: inputs.messageVisit,
    messageAnchorCursor: inputs.messageAnchorCursor ?? saved?.cursor,
    history,
    rowKeyByEventId,
    unfurledWindow,
    transcriptWindow,
    drawsRow,
    unfoldRow,
  });
  // One reader of each for the mount, over the window, folds and reveal engine of the latest
  // render: a new reader would mint a new viewport, and the viewport's pass in this render reads
  // the kind and body length of the rows it brings.
  const rowDrawing: RowDrawing = {
    foldedCallRowIds: folds.foldedCallRowIds,
    openedOutputRowIds: folds.openedOutputRowIds,
    openedSummaryRowIds: folds.openedSummaryRowIds,
    isRevealing: reveal.isRevealing,
  };
  const [renderedRowDrawing] = useState(() => new RenderedRowDrawing(transcriptWindow, rowDrawing));
  renderedRowDrawing.adopt(transcriptWindow, rowDrawing);
  const { heightKindOf, bodyLengthOf, settledRowOf } = renderedRowDrawing;
  // The register moves only on an act that also replaces the log, so it is read with the window
  // the log derived rather than subscribed to on its own.
  const waitingOnPerson = inputs.sessionStore.waitingOnPersonRecords;
  // One index per session, as the windows above keep one derivation each.
  const bridge = usePlatformBridge();
  const changingRowIndex = useSubjectScopedState(
    bridge,
    inputs.sessionStore.sessionId,
    () => new ChangingRowIndex(),
  ).value;
  const changingRowIds = useMemo(
    () => changingRowIndex.changingRowIdsOf(structureWindow, waitingOnPerson),
    [changingRowIndex, structureWindow, waitingOnPerson],
  );
  // The check is re-made when the reveal's held lanes change, since a new check is what has the
  // viewport ask a cut the last check stopped short again.
  const { isRevealing, laneRevision } = reveal;
  const isChangingRow = useCallback(
    (rowKey: string) => changingRowIds.has(rowKey) || isRevealing(rowKey),
    [changingRowIds, isRevealing, laneRevision],
  );
  // One object per change of what it holds, not per render: a frame of arriving text renders the
  // feed, and a fresh object for each was garbage the viewport only reads through a ref.
  const clock = inputs.clock;
  const rememberedRowHeights = inputs.sessionStore.rememberedRowHeights;
  const readBeyondLogEdge = history?.readStretch;
  const jumpToLogEnd = history?.jumpTo;
  const viewportRows = transcriptWindow.viewportRows;
  const viewportOptions = useMemo(
    () => ({
      clock,
      rows: viewportRows,
      messageStore: inputs.sessionStore,
      childValues,
      isChangingRow,
      landingRowKey,
      messageVisit: inputs.messageVisit,
      messageReadBack: saved ? undefined : readBack,
      rememberedRowHeights,
      heightKindOf,
      bodyLengthOf,
      settledRowOf,
      readBeyondLogEdge,
      jumpToLogEnd,
      isRowPrepared: preparedRows.isPrepared,
      isRowHeldOut: preparedRows.isHeldOut,
      holdsRowAfter: preparedRows.holdsRowAfter,
      holdsRowJoiningView: preparedRows.holdsRowJoiningView,
      subscribeToRowWork: preparedRows.subscribeToWork,
      observeRowReach,
      isRowParsed: preparedRows.isRowParsed,
      isRowRevealing: isRevealing,
      frameScheduler,
    }),
    [
      clock,
      viewportRows,
      inputs.sessionStore,
      childValues,
      isChangingRow,
      landingRowKey,
      inputs.messageVisit,
      saved,
      readBack,
      rememberedRowHeights,
      heightKindOf,
      bodyLengthOf,
      settledRowOf,
      readBeyondLogEdge,
      jumpToLogEnd,
      preparedRows.isPrepared,
      preparedRows.isHeldOut,
      preparedRows.holdsRowAfter,
      preparedRows.holdsRowJoiningView,
      preparedRows.subscribeToWork,
      observeRowReach,
      preparedRows.isRowParsed,
      isRevealing,
      frameScheduler,
    ],
  );
  // Once the daemon has discarded this row, subsequent scrolling can establish a new place.
  const readingPlace =
    saved && place && readBack === "not-in-history" ? { ...place, saved: undefined } : place;
  const viewport = useTranscriptViewport(
    viewportOptions,
    firstReadSettled ? readingPlace : undefined,
  );
  // The reader pinning the follow again (Jump to latest, arriving at the tail, a send) puts each
  // long run's window that stops short of its newest calls back on them, so the tail followed is
  // the run's.
  // Keyed on the mode, so a step taken while following keeps its window until the next pin.
  const isFollowing = viewport.snapshot.reading.mode === "following";
  const returnRunWindowsToNewestCalls = folds.returnRunWindowsToNewestCalls;
  useLayoutEffect(() => {
    if (isFollowing) {
      returnRunWindowsToNewestCalls();
    }
  }, [isFollowing, returnRunWindowsToNewestCalls]);
  const readRowWidthPx = viewport.readRowWidthPx;
  // After each render, once the scroll container is attached: a table prepared in this render
  // before the width could be read takes it now, at no cost when none waits.
  useLayoutEffect(() => {
    readRowWidthPxRef.current = readRowWidthPx;
    offListTables.readRowWidth();
  });
  // A scroll brings rows whose text may need parsing, so each sample wakes the markdown worker.
  const { scrollController } = viewport;
  useEffect(
    () =>
      scrollController.subscribeToGeometry((geometry) => {
        if (geometry.cause === "scroll") {
          markdownWorker.wake();
        }
      }),
    [scrollController],
  );
  const stretchMeasure = useStretchMeasure({
    history,
    deriveHeldWindow,
    viewport,
    drawsBody,
    foldsForHistory: folds.foldsForHistory,
    openedOutputRowIds: folds.openedOutputRowIds,
    openedSummaryRowIds: folds.openedSummaryRowIds,
  });
  const { estimatedRowHeightPx } = viewport;
  const screenHeightPx = stretchMeasure.screenHeightPx;
  useLayoutEffect(() => {
    setRunWindowEstimates({ estimatedRowHeightPx, screenHeightPx, isRevealing });
  }, [estimatedRowHeightPx, screenHeightPx, isRevealing]);
  const foldsOpenRunStretch = folds.openRunStretch;
  const openHeldRunStretch = useCallback(
    (runGroup: RunGroup, edge: RunWindowEdge) => {
      foldsOpenRunStretch(runGroup, edge, runWindowInputs.measureOf(structureWindow));
    },
    [foldsOpenRunStretch, runWindowInputs, structureWindow],
  );
  const foldedRunGroupKeys = folds.foldedRunGroupKeys;
  const callWindowOf = useCallback(
    (runGroupKey: string) =>
      foldedRunGroupKeys.has(runGroupKey)
        ? undefined
        : runCallWindows.resolvedWindowOf(runGroupKey),
    [foldedRunGroupKeys, runCallWindows],
  );
  const openRunStretch = useOpenRunStretch({
    history,
    sessionStore: inputs.sessionStore,
    unfurledWindow: structureWindow,
    callWindowOf,
    edgeKeysInReach: readEdgeKeysInReach,
    openHeldStretch: openHeldRunStretch,
  });
  const deriveRowSourceWindows = useCallback(
    (events: readonly ProjectedSessionEvent[], selection: RowSelection): RowSourceWindows => {
      // The waiting rows follow every event read, as they follow the window's.
      const derivedWindow = deriveTranscriptWindow(
        placeSentMessages(events),
        runEntities,
        messageContext,
        dispatchScope,
      );
      // A read starting inside a stretch mints a new header key. Keep selected members
      // visible under it without moving the live windows or writing a reader choice.
      const folded = new Set(folds.foldsForHistory(derivedWindow).foldedRunGroupKeys);
      const windows = runCallWindows.clone();
      const measure = runWindowInputs.measureOf(derivedWindow);
      let startGroup: RunGroup | undefined;
      for (const boundary of [selection.start, selection.end]) {
        if (boundary.at !== "row") continue;
        const key = boundary.rowKey;
        const rowId = derivedWindow.rowsByKey.has(key)
          ? key
          : derivedWindow.rows.find((row) => readDisclosureKey(row.id) === key)?.id;
        if (rowId === undefined) continue;
        const header = derivedWindow.runGroupKeyByRowId.get(rowId);
        const group =
          header === undefined ? undefined : derivedWindow.runGroupByHeaderKey.get(header);
        if (!group) continue;
        folded.delete(group.key);
        if (group === startGroup) {
          // Moving to the second end could cut the first one out of the copy.
          windows.holdSelectedCalls(group, measure);
        } else {
          windows.openStretchAt(group, rowId, measure);
          startGroup = group;
        }
      }
      return {
        unfurledWindow: waitingTailJoin.join(derivedWindow, waitingTail),
        transcriptWindow: foldDrawnSummaries(
          new DrawnRowFilter().filter(
            waitingTailJoin.join(
              new RunGroupFold().fold(derivedWindow, folded, {
                ...runWindowInputs,
                windows,
              }),
              waitingTail,
            ),
            (row) => derivedWindow.dispatches.has(row.id) || inputs.drawsBody(row),
          ),
          folds.openedSummaryRowIds,
        ),
      };
    },
    [
      waitingTailJoin,
      waitingTail,
      folds.foldsForHistory,
      placeSentMessages,
      runEntities,
      messageContext,
      dispatchScope,
      runWindowInputs,
      runCallWindows,
      inputs.drawsBody,
      folds.openedSummaryRowIds,
    ],
  );
  useHistoryLookAhead({
    history,
    sessionStore: inputs.sessionStore,
    measure: stretchMeasure,
    drawnRowCount: transcriptWindow.viewportRows.length,
  });
  // The store keeps the rows an open group's window holds, and the calls a press on an edge line
  // within the band's reach opens onto; a folded group draws no window, so it keeps every row of
  // its stretch the log holds.
  const keptCallWindowOf = useCallback(
    (runGroupKey: string) => {
      const runGroup = unfurledWindow.runGroupByHeaderKey.get(runGroupKey);
      if (foldedRunGroupKeys.has(runGroupKey) || runGroup === undefined) {
        return undefined;
      }
      return runCallWindows.resolvedWindowReaching(
        runGroup,
        runWindowEdgesAmong(runGroupKey, edgeKeysInReach.current),
        runWindowInputs.measureOf(logWindow),
      );
    },
    [foldedRunGroupKeys, runCallWindows, unfurledWindow, logWindow, runWindowInputs],
  );
  useReleaseOutsideWindow({
    history,
    sessionStore: inputs.sessionStore,
    snapshot: viewport.snapshot,
    unfurledWindow,
    transcriptWindow,
    preparingRows: preparedRows.preparingRows,
    callWindowOf: keptCallWindowOf,
  });

  // Registered here, where the session id and the one binding meet, so the session diagnostics a
  // driver process reads can tell a transcript that mounted nothing from one with nothing to
  // mount. The reader is stable, so this registers once per mount rather than once per render.
  const readWindowDiagnostics = viewport.readWindowDiagnostics;
  const diagnosticsSessionId = inputs.sessionStore.sessionId;
  useEffect(
    () => transcriptWindowDiagnostics.register(diagnosticsSessionId, readWindowDiagnostics),
    [diagnosticsSessionId, readWindowDiagnostics],
  );
  useDuplicateRowKeyCapture(
    diagnosticsSessionId,
    viewport.snapshot.keyProjection.duplicateKeyCount,
    inputs.clock,
  );

  // A lane whose row has left this window is dropped, keeping a reply row's text for its foot; a
  // row waiting on a first parse still needs its lane. Asked of the engine's own lanes
  // (at most one per streaming row) rather than walking the whole log on every event. What a row
  // drew is forgotten once the log's window lets the row go; a row only folded away is still held.
  const { retireLanes: retireRevealLanes, forgetDrawnTextOutside } = reveal;
  useEffect(() => {
    retireRevealLanes(
      (laneId) => {
        const row = unfurledWindow.rowsByKey.get(laneId);
        return (
          row === undefined ||
          row.content?.status === "large" ||
          row.content?.status === "unavailable"
        );
      },
      (laneId) => {
        const row = unfurledWindow.rowsByKey.get(laneId);
        return row !== undefined && classifyTranscriptRow(row)?.kind === "agent-message";
      },
    );
    forgetDrawnTextOutside((rowId) => unfurledWindow.rowsByKey.has(rowId));
  }, [retireRevealLanes, forgetDrawnTextOutside, unfurledWindow]);

  return {
    firstReadSettled,
    frameScheduler,
    changingRowIds,
    childLinks,
    childLinksPending,
    dispatches,
    handBackLabels,
    folds,
    unfurledWindow,
    waitingRowByKey,
    transcriptWindow,
    // A held preparation may still be displaying an earlier version of a row.
    renderWindow: transcriptWindow === drawnWindow ? drawnStructure : transcriptWindow,
    continuedRowId: transcriptWindow === drawnWindow ? continuedRowId : undefined,
    reveal,
    viewport,
    offListTables,
    drawnWindowSources,
    preparedBodies,
    toggleCall: preparedRows.toggleCall,
    holdsRowJoiningView: preparedRows.holdsRowJoiningView,
    history,
    rowKeyByEventId,
    messageReadBack: saved ? undefined : readBack,
    openRunStretch,
    unfoldRow,
    deriveRowSourceWindows,
  };
}

/** The row width before the viewport is minted: unknown, so a table off the list waits for it. */
function readNoRowWidth(): undefined {
  return undefined;
}

/** The measure before the viewport has estimates: every call reads zero high. */
const UNMEASURED_RUN_WINDOW: RunWindowMeasure = {
  screenHeightPx: () => 0,
  rowHeightPx: () => 0,
};
