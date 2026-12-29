// The transcript, composed: the find field and the feed. Derivations belong to
// `useTranscriptFeedWindows` and every scroll to the viewport binding; this file arranges the
// pieces and wires their callbacks. There is one viewport binding: a second would leave the find
// walk reading a virtualizer with no element under it, a jump that scrolls nothing. The rows are
// first shown once the first read has landed and the faces they draw in have settled; until then
// they are laid out hidden, so they ask for those faces and measure in them, and the body shows
// `Loading…` past the loading line's delay, or nothing while the line under the session header
// says the window is behind.

import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import "./TranscriptFeed.css";

import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import {
  useCallback,
  useContext,
  useLayoutEffect,
  useMemo,
  useState,
  useSyncExternalStore,
} from "react";
import { childDispatches } from "#renderer/registries/transcript/child.js";
import { WorkflowWindow } from "../../rows/WorkflowRow.js";
import { TranscriptCommands } from "./TranscriptCommands.js";
import { sessionRestore } from "#renderer/services/daemon/session/restore.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import { FindMarksContext } from "../../find/hooks/useFindMarks.js";
import { DimmedRowsContext } from "../../viewport/dimmed-rows.js";

import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { type MissingTargetLineProps } from "#renderer/components/MissingTargetLine/MissingTargetLine.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useUntilNextAct } from "#renderer/hooks/useUntilNextAct.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { findReadRefusal } from "#renderer/lib/reads/wire-state.js";
import { RowRevealProvider } from "../../reveal/components/RowRevealProvider.js";
import { AskRail } from "../../viewport/components/AskRail.js";
import { TranscriptViewport } from "../../viewport/components/TranscriptViewport.js";
import { LoadEarlier } from "../../history/components/LoadEarlier.js";
import { type TranscriptBodyRead } from "#renderer/services/daemon/transcript/body.js";
import { type TranscriptPageRead } from "#renderer/services/daemon/transcript/page.js";
import { TranscriptFeedHeader } from "./TranscriptFeedHeader.js";
import { useTranscriptRowRenderer } from "../hooks/useTranscriptRowRenderer.js";
import { useFullBodyReads } from "../hooks/useFullBodyReads.js";
import { FullBodyReadsContext } from "../../rows/full-body-reads.js";
import { classifyTranscriptRow } from "../../rows/kind.js";
import { toolArguments } from "../../rows/tool-arguments.js";
import { toolRowHeadingOf } from "../../rows/tool-heading.js";
import { WorkspaceFiles } from "#renderer/components/Markdown/WorkspaceFile.js";
import { OffListPatches, type SelectedPatches } from "../../rows/off-list-patches.js";
import { OffListPatchFrames } from "../../rows/bodies/OffListPatchFrames.js";
import { OffListTableFrames } from "../../rows/bodies/OffListTableFrames.js";
import { ListedBodiesContext } from "../../rows/markdown/table-window/context.js";
import { PreparedBodiesContext } from "../../rows/prepared-bodies.js";
import { DrawnWindowSourcesContext } from "#renderer/components/TranscriptBodyViewport/drawn-window-sources.js";
import {
  useDependentReadFailed,
  useSessionDegraded,
} from "#renderer/store/session/hooks/useSessionInitialized.js";
import { type ProjectedFullBody } from "#renderer/store/session/entities/vocabulary.js";
import { type SessionStore } from "#renderer/store/session/store.js";
import type { GoneSessionRaise } from "#renderer/store/window/store.js";
import { type TranscriptRowRenderer } from "../../rows/renderer.js";
import type { EventCursor } from "@ai-sidekicks/contracts/session/id";
import { useCommandLanding } from "../hooks/useCommandLanding.js";
import { isRunSettled } from "#renderer/lib/run-state.js";
import { useTranscriptFeedWindows } from "../hooks/useTranscriptFeedWindows.js";
import { useTranscriptFindAndJump } from "../hooks/useTranscriptFindAndJump.js";
import { useTranscriptStructureActs } from "../hooks/useTranscriptStructureActs.js";
import { useFirstDraw } from "../../hooks/useFirstDraw.js";
import { ConversationSelection } from "./ConversationSelection.js";
import { useConversationCopy } from "../../copy/hooks/useConversationCopy.js";
import {
  readLargeBodyRowId,
  readRowBodyText,
  readRowText,
  type RowTextSources,
} from "../../copy/row-text.js";
import { RowToggleProvider, type RowToggle } from "../../rows/RowToggleProvider.js";
import { densityFor } from "../fold-state.js";
import { rowBesideRunWindowEdge, type RunWindowEdge } from "../../runs/call-window.js";
import { type RunGroup } from "../../runs/groups.js";
import { type TranscriptWindowModel } from "../../window/transcript-window.js";
import { useQueueFeed, useQueueRepairRead } from "../../queue/feed.js";
import { queueCallsThroughDaemon } from "../../queue/services/daemon-calls.js";
import { useWaitingRows } from "../../queue/hooks/useWaitingRows.js";
import { WaitingRowsChannel, WaitingRowsContext } from "../../queue/waiting-rows.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** What the feed is a log of and the row body it draws each row through. */
export interface TranscriptFeedProps {
  readonly uiStateStore?: UiStateStore | undefined;
  readonly sessionStore: SessionStore;
  readonly child?: ChildRunLink | undefined;
  readonly parentStore?: SessionStore | undefined;
  readonly isActive?: boolean;
  readonly readChildPage?: ((afterCursor: EventCursor) => void) | undefined;
  readonly hasLaterChildPage?: boolean | undefined;
  /** The registered row renderer. Resolved by the pane, so this file reads no registry. */
  readonly rowRenderer: TranscriptRowRenderer;
  /** Names the feed for a screen reader walking the window. */
  readonly feedLabel: string;
  /**
   * The `transcript.read` the history past the store's window is read with. A composition with
   * none mounts no `Load earlier` and reads nothing past the rows it was given.
   */
  readonly readTranscriptPage?: TranscriptPageRead | undefined;
  /**
   * The `transcript.body.read` a large body is read in full with when its control is pressed. A
   * composition with none offers no control and draws a large body as not read.
   */
  readonly readTranscriptBody?: TranscriptBodyRead | undefined;
  /**
   * The event cursor of the message to open at, or `undefined` to open at the bottom. A message
   * older than the window is reached by reading back through `readTranscriptPage`; a cursor no
   * read holds, down to the start of history, opens at the bottom too.
   */
  readonly messageAnchorCursor?: string | undefined;
  /**
   * How many times the window's route was written, so a link followed again raises its line
   * again. Absent, the feed draws a line for its first arrival alone.
   */
  readonly routeWriteCount?: number | undefined;
  /** The line the route's last write raised, moving here off a gone session; `undefined` if not. */
  readonly goneSessionTarget?: GoneSessionRaise["target"] | undefined;
  /**
   * Whether the service is out of reach, so each waiting row reads `Queued`. Absent, the
   * composition follows no connection and no waiting row says so.
   */
  readonly isServiceUnreachable?: boolean | undefined;
}

/**
 * The session's log: the find field and the rows. A component of
 * its own because it cannot exist without a session store, so the pane holds the no-session arm
 * as an ordinary render instead of a conditional hook.
 */
export function TranscriptFeed(props: TranscriptFeedProps): React.JSX.Element {
  const clock = useClock();
  // The session's queue, whose waiting messages are the transcript's last rows.
  const bridge = usePlatformBridge();
  const childHandle = props.child?.childHandle;
  const queueCalls = useMemo(
    () => queueCallsThroughDaemon(bridge, props.sessionStore, childHandle),
    [bridge, props.sessionStore, childHandle],
  );
  const queue = useQueueFeed(bridge, props.sessionStore.sessionId, queueCalls);
  useQueueRepairRead(bridge, props.sessionStore, queueCalls);
  const command = useCommandLanding(
    props.sessionStore,
    props.child?.childRunId ?? String(props.routeWriteCount ?? 0),
    props.readChildPage,
  );
  const windows = useTranscriptFeedWindows({
    uiStateStore: props.uiStateStore,
    child: props.child,
    hasLaterChildPage: props.hasLaterChildPage,
    parentStore: props.parentStore,
    sessionStore: props.sessionStore,
    clock,
    messageVisit: command.visit,
    messageAnchorCursor: command.cursor ?? props.messageAnchorCursor,
    readTranscriptPage: props.readTranscriptPage,
    drawsBody: props.rowRenderer.drawsBody,
    prepareRow: props.rowRenderer.prepareRow,
    queueItems: queue.items,
    retriedItemFrom: queue.retriedItemFrom,
  });
  const { folds, transcriptWindow, viewport, history } = windows;
  const restore = sessionRestore(props.sessionStore, bridge, clock);
  const resend = useSyncExternalStore(restore.subscribe, () => {
    const reading = restore.snapshot();
    return reading?.phase === "restoring" && reading.edit ? reading : undefined;
  });
  const dimmedRows = useMemo(() => {
    if (resend?.sourceSequence === undefined) {
      return undefined;
    }
    const group = new Set<unknown>(resend.question?.preview.undoneTogether);
    const affected = new Set<string>();
    let first = resend.sourceSequence;
    for (const row of windows.unfurledWindow.rows) {
      if (row.sequence < first && group.has(projectedPayload(row)["queueItemId"])) {
        first = row.sequence;
      }
      if (row.sequence >= first && !transcriptWindow.supersededRowIds.has(row.id)) {
        affected.add(row.id);
        const header = transcriptWindow.runGroupKeyByRowId.get(row.id);
        if (header !== undefined) {
          affected.add(header);
        }
      }
    }
    return affected;
  }, [resend, windows.unfurledWindow, transcriptWindow]);
  const isDrawable = useFirstDraw(windows);
  // A link whose message the whole history does not hold, or that named a session no longer there,
  // says so in `Jump to latest`'s place instead of moving the page, until the next act.
  const arrivalKey = String(props.routeWriteCount ?? 0);
  const isMessageNotFoundStanding = useUntilNextAct(
    windows.messageReadBack === "not-in-history" ? arrivalKey : undefined,
  );
  const isGoneSessionStanding = useUntilNextAct(
    props.goneSessionTarget === undefined ? undefined : arrivalKey,
  );
  // The line under the session header stands whenever either holds, and nothing repeats it.
  const isWindowDegraded = useSessionDegraded(props.sessionStore);
  const isDependentReadFailed = useDependentReadFailed(props.sessionStore);
  const fullBodyReads = useFullBodyReads(props.sessionStore, props.readTranscriptBody);
  // A step opens the fold that hides its match and reads history only when needed.
  const findAndJump = useTranscriptFindAndJump({
    sessionStore: props.sessionStore,
    history,
    rowKeyByEventId: windows.rowKeyByEventId,
    rowsByKey: windows.unfurledWindow.rowsByKey,
    childRunId: props.child?.childRunId,
    locate: command.locate,
    systemMessageByRowId: windows.unfurledWindow.systemMessageByRowId,
    openedSummaryRowIds: folds.openedSummaryRowIds,
    rows: windows.unfurledWindow.rows,
    areRowsShown: isDrawable,
    unfoldRow: windows.unfoldRow,
    revealMatch: (row) => {
      if (classifyTranscriptRow(row)?.kind === "tool-call") {
        if (toolArguments(row)?.kind === "large") fullBodyReads?.open(row.id);
        if (row.content?.status === "large") {
          const outputId = toolRowHeadingOf(row).outputId;
          if (outputId !== undefined) fullBodyReads?.open(outputId);
        }
      } else if (row.content?.status === "large") {
        fullBodyReads?.open(row.id);
      }
      if (folds.foldedCallRowIds.has(row.id)) folds.toggleCall(row.id);
      if (
        (row.type === "agent.thinking.updated" ||
          row.type === "user.message.sent" ||
          row.type === "agent.toolCall.invoked") &&
        !folds.openedOutputRowIds.has(row.id)
      ) {
        folds.openOutput(row.id);
      }
      if (
        windows.unfurledWindow.systemMessageByRowId.get(row.id)?.summary !== undefined &&
        !folds.openedSummaryRowIds.has(row.id)
      ) {
        folds.toggleSummary(row.id);
      }
    },
    jumpToRow: viewport.jumpToRow,
    focusTranscriptViewport: viewport.focusScrollContainer,
  });
  const { find, onStep, currentRow, missingCursor } = findAndJump;
  const isFindTargetMissing = useUntilNextAct(missingCursor);
  const { scrollController, rowStartPx } = viewport;
  const marks = useMemo(
    () =>
      find.isOpen && find.result.query.trim() !== ""
        ? {
            query: find.result.query,
            currentRow,
            viewport: { scrollController, rowStartPx },
            visit: find.selected ?? {},
          }
        : undefined,
    [find.isOpen, find.result.query, find.selected, currentRow, scrollController, rowStartPx],
  );

  // Every fold is held, then made: the viewport reads where the pressed row stands before the
  // press changes the rows, and keeps it there once they are laid out again.
  const { holdRowInPlace, holdRowNearestMiddle } = viewport;
  const {
    foldedRunGroupKeys,
    foldedCallRowIds,
    toggleCall,
    openedOutputRowIds,
    openOutput,
    toggleOutput,
    openedSummaryRowIds,
    foldEveryRunGroup,
    unfoldEveryRunGroup,
  } = folds;
  const toggleFoldedRunGroup = folds.toggleRunGroup;
  // A header's key is the key of the run group it heads.
  const toggleRunGroup = useCallback(
    (runGroupKey: string) => {
      holdRowInPlace(runGroupKey);
      toggleFoldedRunGroup(runGroupKey);
    },
    [holdRowInPlace, toggleFoldedRunGroup],
  );
  const toggleOpenedSummary = folds.toggleSummary;
  const toggleSummary = useCallback(
    (rowId: string, summaryKey: string | readonly string[] = rowId) => {
      holdRowInPlace(rowId);
      toggleOpenedSummary(summaryKey);
    },
    [holdRowInPlace, toggleOpenedSummary],
  );
  // The row beside the pressed edge holds where it stands while the next stretch lands past it.
  const runCallWindows = folds.runCallWindows;
  const openWindowedRunStretch = windows.openRunStretch;
  const openRunStretch = useCallback(
    (runGroup: RunGroup, edge: RunWindowEdge) => {
      const window = runCallWindows.resolvedWindowOf(runGroup.key);
      const besideRowId =
        window === undefined ? undefined : rowBesideRunWindowEdge(runGroup, window, edge);
      if (besideRowId !== undefined) {
        holdRowInPlace(besideRowId);
      }
      openWindowedRunStretch(runGroup, edge);
    },
    [runCallWindows, holdRowInPlace, openWindowedRunStretch],
  );
  const toggleCallOncePrepared = windows.toggleCall;
  const { cardFolds } = folds;
  const rowToggle = useMemo<RowToggle>(
    () => ({
      cardFolds,
      toggleCallFold: (rowId) => {
        toggleCallOncePrepared(rowId, () => {
          holdRowInPlace(rowId);
          toggleCall(rowId);
        });
      },
      openOutput: (rowId) => {
        holdRowInPlace(rowId);
        openOutput(rowId);
      },
      toggleOutput: (rowId) => {
        holdRowInPlace(rowId);
        toggleOutput(rowId);
      },
      holdRowInPlace,
    }),
    [cardFolds, toggleCallOncePrepared, holdRowInPlace, toggleCall, openOutput, toggleOutput],
  );
  // Named off the props object because the callback below keys on it and `props` is a fresh
  // object every render; depending on the whole object rebuilt `renderRow` on every render and
  // re-rendered every mounted row.
  const renderTranscriptRow = props.rowRenderer.render;
  const frameStore = useContext(WorkflowWindow);
  const foldStore = props.sessionStore;
  const sessionStore = props.parentStore ?? foldStore;
  const { dispatches, childLinks } = windows;
  // A verified launch is already a member of an activity group. Only a standalone
  // dispatch has its own header, both on screen and in the palette's fold actions.
  const membership = transcriptWindow.runGroupKeyByRowId;
  const standaloneDispatches = useMemo(
    () => new Set([...dispatches.keys()].filter((key) => !membership.has(key))),
    [dispatches, membership],
  );
  const renderDispatch = useCallback(
    (key: string) => {
      const ids = dispatches.get(key);
      if (ids === undefined) return undefined;
      const Dispatch = childDispatches.renderer();
      if (Dispatch === undefined || frameStore === undefined)
        throw new Error("No sidekick dispatch view is registered for this window.");
      return (
        <Dispatch
          bridge={bridge}
          frameStore={frameStore}
          sessionStore={sessionStore}
          foldStore={foldStore}
          links={childLinks}
          childRunIds={ids}
          disclosure={
            standaloneDispatches.has(key)
              ? { isOpen: !foldedRunGroupKeys.has(key), onToggle: () => toggleRunGroup(key) }
              : undefined
          }
        />
      );
    },
    [
      bridge,
      frameStore,
      sessionStore,
      foldStore,
      dispatches,
      standaloneDispatches,
      childLinks,
      foldedRunGroupKeys,
      toggleRunGroup,
    ],
  );
  const { renderRow, continuedRow } = useTranscriptRowRenderer(
    {
      renderDispatch,
      changingRowIds: windows.changingRowIds,
      transcriptWindow: windows.renderWindow,
      foldedRunGroupKeys,
      foldedCallRowIds,
      openedOutputRowIds,
      openedSummaryRowIds,
      toggleRunGroup,
      toggleSummary,
      runCallWindows,
      openRunStretch,
      renderTranscriptRow,
    },
    windows.continuedRowId,
    transcriptWindow,
  );

  // The palette's chords cannot import this component, so the feed adopts the mounted transcript
  // for its lifetime; what each act does is its own module's. A press that would change no group
  // holds nothing, so it leaves a reader following the tail where they are.
  const runGroupByHeaderKey = transcriptWindow.runGroupByHeaderKey;
  const runGroupKeys = useMemo(
    () => [...runGroupByHeaderKey.keys(), ...standaloneDispatches],
    [runGroupByHeaderKey, standaloneDispatches],
  );
  const foldEveryRun = useCallback(() => {
    if (runGroupKeys.every((runGroupKey) => foldedRunGroupKeys.has(runGroupKey))) {
      return;
    }
    // A member row leaves with its group; a header or a row outside every group stays.
    holdRowNearestMiddle((rowKey) => !transcriptWindow.runGroupKeyByRowId.has(rowKey));
    foldEveryRunGroup(runGroupKeys);
  }, [runGroupKeys, foldedRunGroupKeys, holdRowNearestMiddle, transcriptWindow, foldEveryRunGroup]);
  const unfoldEveryRun = useCallback(() => {
    if (!runGroupKeys.some((runGroupKey) => foldedRunGroupKeys.has(runGroupKey))) {
      return;
    }
    holdRowNearestMiddle(() => true);
    unfoldEveryRunGroup(runGroupKeys);
  }, [runGroupKeys, foldedRunGroupKeys, holdRowNearestMiddle, unfoldEveryRunGroup]);
  useTranscriptStructureActs(
    {
      openFind: findAndJump.onOpen,
      closeFind: findAndJump.onClose,
      stepFind: onStep,
      stepAsk: (direction) => {
        const middle = viewport.middleRowKey();
        const row = middle === undefined ? undefined : transcriptWindow.rowsByKey.get(middle);
        command.stepAsk(row?.cursor, direction);
      },
      jumpToTail: viewport.jumpToTail,
      foldEveryRun,
      unfoldEveryRun,
    },
    runGroupKeys.length > 0,
    props.isActive,
  );
  const clockLocale = useClockLocale();
  const ownerWindow = useOwnerWindow();
  const revealChannel = windows.reveal.channel;
  const childrenByRunId = useMemo(
    () => new Map<string, ChildRunLink>(childLinks.map((child) => [child.childRunId, child])),
    [childLinks],
  );
  const { foldsForHistory } = folds;
  // A selection can span pages no longer mounted. Resolve that window's calls once,
  // before deciding which large bodies to read, and keep the same folds for its text.
  const copyDensityOf = useMemo(() => {
    const readings = new WeakMap<TranscriptWindowModel, RowTextSources["densityOf"]>();
    return (model: TranscriptWindowModel) => {
      const held = readings.get(model);
      if (held) return held;
      const calls = foldsForHistory(model).foldedCallRowIds;
      const densityOf = (rowId: string) => densityFor(rowId, calls);
      readings.set(model, densityOf);
      return densityOf;
    };
  }, [foldsForHistory]);
  const rowTextSources = useCallback(
    (
      rowTextWindow: TranscriptWindowModel,
      fullBodyOf: (rowId: string) => ProjectedFullBody | undefined,
    ): RowTextSources => ({
      transcriptWindow: rowTextWindow,
      childrenByRunId,
      foldedRunGroupKeys,
      directory: sessionDirectoryFeeds.stateOf(sessionDirectoryFeedFor(bridge)),
      reveal: revealChannel,
      densityOf: copyDensityOf(rowTextWindow),
      fullBodyOf,
      clockLocale,
      openedOutputRowIds,
      openedSummaryRowIds,
      view: ownerWindow,
    }),
    [
      bridge,
      revealChannel,
      copyDensityOf,
      childrenByRunId,
      foldedRunGroupKeys,
      clockLocale,
      openedOutputRowIds,
      openedSummaryRowIds,
      ownerWindow,
    ],
  );
  const [offListPatches] = useState(() => new OffListPatches());
  const isProject = useContext(WorkspaceFiles)?.isProject;
  const { readRowWidthPx } = viewport;
  const capturePatches = useCallback(
    (signal: AbortSignal) =>
      isProject
        ? offListPatches.capture(
            cardFolds,
            ownerWindow,
            readRowWidthPx(),
            scrollController.geometry?.viewportHeight,
            signal,
          )
        : undefined,
    [isProject, cardFolds, ownerWindow, offListPatches, readRowWidthPx, scrollController],
  );
  const rowText = useCallback(
    (
      rowKey: string,
      rowTextWindow: TranscriptWindowModel,
      fullBodyOf: (rowId: string) => ProjectedFullBody | undefined,
      patches: SelectedPatches | undefined,
    ) => readRowText(rowKey, { ...rowTextSources(rowTextWindow, fullBodyOf), patches }),
    [rowTextSources],
  );
  const rowBodyText = useCallback(
    (
      rowKey: string,
      rowTextWindow: TranscriptWindowModel,
      fullBodyOf: (rowId: string) => ProjectedFullBody | undefined,
    ) => readRowBodyText(rowKey, rowTextSources(rowTextWindow, fullBodyOf)),
    [rowTextSources],
  );
  const largeBodyRowIdOf = useCallback(
    (rowKey: string, rowTextWindow: TranscriptWindowModel) =>
      readLargeBodyRowId(rowKey, {
        transcriptWindow: rowTextWindow,
        reveal: revealChannel,
        densityOf: copyDensityOf(rowTextWindow),
      }),
    [revealChannel, copyDensityOf],
  );
  const readPage = props.readTranscriptPage;
  const deriveRowSourceWindows = windows.deriveRowSourceWindows;
  const copyHistory = useMemo(
    () =>
      readPage === undefined
        ? undefined
        : { sessionStore: props.sessionStore, readPage, deriveRowSourceWindows },
    [props.sessionStore, readPage, deriveRowSourceWindows],
  );
  const { readSelection, copyConversation } = useConversationCopy({
    selectionTracker: viewport.selectionTracker,
    selectedRowKeys: viewport.selectedRowKeys,
    rowSourceWindows: { unfurledWindow: windows.unfurledWindow, transcriptWindow },
    rowText,
    capturePatches,
    rowBodyText,
    largeBodyRowIdOf,
    fullBodyReads,
    drawnWindowSources: windows.drawnWindowSources,
    history: copyHistory,
  });

  const hasConversation =
    transcriptWindow.viewportRows.length > 0 ||
    history?.state.earlier.hasMore ||
    history?.state.later.hasMore ||
    history?.state.inside.hasMore;
  const hasActiveTurn =
    props.child === undefined
      ? transcriptWindow.liveRunIds.size > 0
      : !isRunSettled(props.child.state);
  const waitingRows = useWaitingRows({
    sessionStore: props.sessionStore,
    queue,
    waitingRowByKey: windows.waitingRowByKey,
    handBackLabels: windows.handBackLabels,
    hasActiveTurn,
    isServiceUnreachable: props.isServiceUnreachable ?? false,
    clock,
  });
  // Adopted as the feed renders, so a row this render draws reads it, and said once it commits, so
  // a row that did not render for it reads it too.
  const [waitingRowsChannel] = useState(() => new WaitingRowsChannel());
  waitingRowsChannel.adopt(waitingRows);
  useLayoutEffect(() => {
    waitingRowsChannel.publish();
  }, [waitingRowsChannel, waitingRows]);
  // A refused read of the queue says so where its rows would stand once the app's own retries are
  // spent, and nothing while it still retries by itself; the cause went to the diagnostic capture,
  // and the line names none.
  const queueReadRefusal = queue.readRetryStanding === "spent" ? findReadRefusal(queue) : undefined;

  // `Load earlier` comes from `history/`, over the daemon's verdict about the log before the head.
  return (
    <div className="meridian-transcript-feed">
      {isDrawable ? (
        <ConversationSelection
          tracker={viewport.selectionTracker}
          read={readSelection}
          sessionStore={props.sessionStore}
        />
      ) : null}
      <div className="meridian-transcript-feed__head">
        {props.child === undefined && props.isActive !== false ? (
          <TranscriptCommands
            copyConversation={
              isDrawable && copyHistory !== undefined && hasConversation
                ? copyConversation
                : undefined
            }
            session={props.sessionStore}
            transcript={windows.unfurledWindow}
            reveal={revealChannel}
          />
        ) : null}
        {find.isOpen ? (
          <div className="meridian-transcript-feed__find">
            <TranscriptFeedHeader findAndJump={findAndJump} />
            {find.refusal === undefined ? null : (
              <InlineRefusal
                code={find.refusal.code}
                detail={find.refusal.detail}
                attempt={find.refusal}
                onTryAgain={find.refresh}
              />
            )}
          </div>
        ) : null}
        {command.refusal === undefined ? null : (
          <InlineRefusal
            code={command.refusal.code}
            detail={command.isAsk ? "Couldn't find the message" : "Couldn't find the command"}
            attempt={command.refusal}
          />
        )}
      </div>
      <div className="meridian-transcript-feed__body">
        <FindMarksContext value={marks}>
          <RowToggleProvider rowToggle={rowToggle}>
            <RowRevealProvider channel={revealChannel}>
              <FullBodyReadsContext value={fullBodyReads}>
                <ListedBodiesContext value={windows.offListTables}>
                  <PreparedBodiesContext value={windows.preparedBodies}>
                    <DrawnWindowSourcesContext value={windows.drawnWindowSources}>
                      <WaitingRowsContext value={waitingRowsChannel}>
                        <DimmedRowsContext value={dimmedRows}>
                          <TranscriptViewport
                            binding={viewport}
                            askRail={
                              props.child === undefined &&
                              props.readTranscriptPage &&
                              props.isActive !== false &&
                              isDrawable ? (
                                <AskRail
                                  key={props.sessionStore.sessionId}
                                  session={props.sessionStore}
                                  binding={viewport}
                                  rows={transcriptWindow.rows}
                                  onJump={command.jumpToAsk}
                                />
                              ) : undefined
                            }
                            renderRow={renderRow}
                            continuedRow={continuedRow}
                            feedLabel={props.feedLabel}
                            emptyTitle={props.child === undefined ? undefined : "No output yet"}
                            firstReadSettled={windows.firstReadSettled}
                            isShown={isDrawable}
                            hasActiveTurn={hasActiveTurn}
                            hasLaterContent={() =>
                              history?.state.later.hasMore ||
                              runGroupKeys.some(
                                (key) =>
                                  !foldedRunGroupKeys.has(key) &&
                                  (runCallWindows.resolvedWindowOf(key)?.laterCount ?? 0) > 0,
                              )
                            }
                            earlierHistoryControl={
                              history === undefined ? undefined : <LoadEarlier history={history} />
                            }
                            tailLine={
                              queueReadRefusal === undefined ? undefined : (
                                <InlineRefusal
                                  code={queueReadRefusal.code}
                                  detail="Couldn't load queued messages"
                                  isQuiet
                                  onTryAgain={queue.readAgain}
                                  attempt={queueReadRefusal}
                                />
                              )
                            }
                            missingTarget={missingTargetOf(
                              isGoneSessionStanding ? props.goneSessionTarget : undefined,
                              isMessageNotFoundStanding || isFindTargetMissing,
                              missingCursor ?? arrivalKey,
                            )}
                          />
                        </DimmedRowsContext>
                      </WaitingRowsContext>
                    </DrawnWindowSourcesContext>
                  </PreparedBodiesContext>
                </ListedBodiesContext>
              </FullBodyReadsContext>
            </RowRevealProvider>
          </RowToggleProvider>
        </FindMarksContext>
        {isDrawable || isWindowDegraded || isDependentReadFailed ? null : (
          <div className="meridian-transcript-feed__loading">
            <LoadingNotice title="Loading…" clock={clock} />
          </div>
        )}
        <OffListTableFrames offList={windows.offListTables} />
        <OffListPatchFrames offList={offListPatches} held={cardFolds} />
      </div>
    </div>
  );
}

/** The missing-target line standing in the dock, a gone session's before a gone message's. */
function missingTargetOf(
  standingGoneSessionTarget: GoneSessionRaise["target"] | undefined,
  isMessageNotFoundStanding: boolean,
  raisedKey: string,
): MissingTargetLineProps | undefined {
  if (standingGoneSessionTarget !== undefined) {
    return { target: standingGoneSessionTarget, raisedKey };
  }
  return isMessageNotFoundStanding ? { target: "message", raisedKey } : undefined;
}
