import { COPY_OUTCOME_WORDS } from "#renderer/components/CopyButton/CopyButton.js";
import { useCallback, useContext, useEffect, useMemo, useRef, useState } from "react";

import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { hasSelectedInputText } from "#renderer/lib/editable-target.js";
import { ViewDismissalsContext } from "#renderer/hooks/useViewDismissal.js";
import { findComposerRenderers } from "#renderer/registries/composer/registry.js";
import type { ReadRound } from "#renderer/lib/reads/scope.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { markdownWorker } from "#renderer/components/Markdown/worker/connection.js";
import type { PiecedText } from "#renderer/lib/text/pieces.js";
import { startSlice } from "#renderer/lib/work-slices.js";
import { type TranscriptPageRead } from "#renderer/services/daemon/transcript/page.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import {
  copyOnceBuilt,
  copyReadyContent,
  type PiecedTextClipboardContent,
} from "#renderer/services/platform/clipboard/late-copy.js";
import { primarySelectionFor } from "#renderer/services/platform/primary-selection/host.js";
import type { ProjectedSessionEvent } from "#renderer/store/session/entities/vocabulary.js";
import { type SessionStore } from "#renderer/store/session/store.js";
import type { SelectedPatches } from "../../rows/off-list-patches.js";
import { type FullBodyReads } from "../../rows/full-body-reads.js";
import type {
  DrawnWindowSource,
  DrawnWindowSources,
} from "#renderer/components/TranscriptBodyViewport/drawn-window-sources.js";
import { KeptEndRows } from "../end-row.js";
import { readRunWindowEdgeKey } from "../../runs/call-window.js";
import {
  CONVERSATION_END,
  CONVERSATION_START,
  rowKeyOf,
  type RowSelection,
} from "../../viewport/selection/record.js";
import { type ViewportSelectionTracker } from "../../viewport/selection/tracker.js";
import { rowSourceSpanReader, type RowSourceWindows } from "../../window/row-sources.js";
import { type TranscriptWindowModel } from "../../window/transcript-window.js";
import {
  ConversationCopyBuild,
  type ConversationCopyRows,
  type ConversationCopyStep,
  type FullBodyOf,
} from "../conversation-copy.js";
import { type SelectedPart } from "../conversation-selection.js";
import { hasRunWindowEdge, rowKeysWithRunWindowCuts } from "../run-window-cuts.js";
import {
  readSelectedEvents,
  SelectionEventSpanRecord,
  type HeldTranscript,
  type SelectionEventSpan,
} from "../selection-events.js";

/** Where a copy of the conversation reads its selection and its rows' text. */
export interface ConversationCopySource {
  /** The viewport's record of the selection, kept while rows it runs through are let go. */
  readonly selectionTracker: ViewportSelectionTracker;
  /**
   * The keys of the rows the log holds of the selection, in log order, an end of the conversation
   * reaching the log's edge row on its side; empty unless the log holds the rows of both ends.
   */
  readonly selectedRowKeys: () => readonly string[];
  /** The windows the viewport was handed, which the events of a selection's ends are read from. */
  readonly rowSourceWindows: RowSourceWindows;
  /**
   * A whole row's text from the source it is drawn from, as `transcriptWindow` holds it, a large
   * body as `fullBodyOf` read it in full: at once, or once it is read in slices.
   */
  readonly rowText: (
    rowKey: string,
    transcriptWindow: TranscriptWindowModel,
    fullBodyOf: FullBodyOf,
    patches: SelectedPatches | undefined,
  ) => SelectedPart | Promise<SelectedPart> | undefined;
  /** Snapshot project-only patch disclosures when the copy starts, before any history read. */
  readonly capturePatches?: (signal: AbortSignal) => SelectedPatches | undefined;
  /**
   * The text of a row's body alone, read as `rowText` reads it: at once, or once a long output is
   * stripped of its escape sequences in slices.
   */
  readonly rowBodyText: (
    rowKey: string,
    transcriptWindow: TranscriptWindowModel,
    fullBodyOf: FullBodyOf,
  ) => string | Promise<string> | undefined;
  /** The id of the row at `rowKey` when its text reads a large body, read in full first. */
  readonly largeBodyRowIdOf: (
    rowKey: string,
    transcriptWindow: TranscriptWindowModel,
  ) => string | undefined;
  /** What a copy reads a large body in full through, or `undefined` where none is read. */
  readonly fullBodyReads: Pick<FullBodyReads, "readFullBody"> | undefined;
  /** What the feed's windows draw from, which a copy reads a spacer's undrawn items from. */
  readonly drawnWindowSources: DrawnWindowSources;
  /** How rows the store let go are read back, or `undefined` for a composition with no history. */
  readonly history: ConversationCopyHistory | undefined;
}

/** What a copy reads the rows the store let go through. */
export interface ConversationCopyHistory {
  readonly sessionStore: SessionStore;
  readonly readPage: TranscriptPageRead;
  /**
   * The windows over `events`: unfolded, and as the feed would draw them, folded and cut as the
   * reader's runs stand.
   */
  readonly deriveRowSourceWindows: (
    events: readonly ProjectedSessionEvent[],
    selection: RowSelection,
  ) => RowSourceWindows;
}

/** A copy whose rows the store let go, as it stood when the key was pressed. */
interface HistoryCopy {
  readonly patches: SelectedPatches | undefined;
  readonly selection: RowSelection;
  readonly span: SelectionEventSpan;
  /** Each end row as it was drawn, taken before anything waits. */
  readonly endRows: KeptEndRows;
  readonly held: HeldTranscript;
}

/** The rows a copy runs across, in log order, and where each is read from. */
interface RowSpanCopy {
  readonly signal: AbortSignal;
  readonly patches: SelectedPatches | undefined;
  readonly selection: RowSelection;
  /** The rows' keys, each edge line of a run's window in place of the rows it cut. */
  readonly rowKeys: readonly string[];
  /** The log unfolded, which holds every row a key names, a run's cut rows among them. */
  readonly unfurledWindow: TranscriptWindowModel;
  /** An end row as it was drawn, or `undefined` when no drawing of it is kept. */
  readonly endRowElement: (rowKey: string) => Element | undefined;
  /** The source a spacer of an end row names, as it is drawn or was kept. */
  readonly drawnSourceOf: (sourceKey: string) => DrawnWindowSource | undefined;
}

/** A copy built at once, or one still building in slices from its end rows as they were drawn. */
type CopyBuilding =
  | Extract<ConversationCopyStep, { isBuilt: true }>
  | { readonly isBuilt: false; readonly build: ConversationCopyBuild };

/**
 * The rest of a copy's build, in slices: it hands the copy's plain text to `onText` as soon as
 * every row is read, and resolves the whole content.
 */
type CopyFinish = (
  onText: (text: PiecedText) => void,
) => Promise<PiecedTextClipboardContent | undefined>;

/** Where a copy's failures are recorded from in the window's diagnostics. */
const CONVERSATION_COPY_SOURCE = "features/transcript/useConversationCopy";

/**
 * The palette uses the same read and write with both conversation ends, without touching the
 * page selection. A command failure goes back to its caller.
 * Answers the page's `copy` for one conversation while it is mounted. A copy of a selection in the
 * conversation, or crossing it, goes through main as its flavors, read from the viewport's record
 * of it, while focus may sit in the message box; the page's text around a crossing selection is
 * joined in document order. A selection that misses the conversation is left to the platform. The
 * first conversation that writes a copy takes it, so with several open, one write reaches the
 * clipboard. A selection the store let rows of go is read back a page at a time between the events
 * its ends sit in. A copy is built a slice at a time, so it holds no frame however long, and a
 * large body it takes in is read in full just before its row, opened or not. A copy built at once
 * is written whole in one write. One that builds longer writes its plain text as soon as every row
 * is read, only while the clipboard holds what it held when the key was pressed, then adds its
 * formatted flavor only while the clipboard still holds that text, so a newer copy made meanwhile,
 * here or in another app, stands. Nothing is written when a page or a body is refused; the newest
 * copy wins. A selection settled in the conversation, by a drag or the keys, hands the same text to
 * the system's primary selection. A refused write or read is said aloud.
 */
export function useConversationCopy(source: ConversationCopySource): {
  readonly readSelection: () => Promise<string | undefined>;
  readonly copyConversation: () => Promise<void>;
} {
  const copyWhole = useRef<(() => Promise<void>) | undefined>(undefined);
  const copyConversation = useCallback(async () => {
    if (copyWhole.current === undefined)
      throw new Error("The conversation is no longer available.");
    await copyWhole.current();
  }, []);
  const readSelection = useRef<(() => Promise<string | undefined>) | undefined>(undefined);
  const bridge = usePlatformBridge();
  const announce = useAnnounce();
  const ownerWindow = useOwnerWindow();
  const {
    selectionTracker,
    selectedRowKeys,
    rowText,
    capturePatches,
    rowBodyText,
    largeBodyRowIdOf,
    fullBodyReads,
    drawnWindowSources,
    history,
  } = source;
  const primarySelection = useMemo(() => primarySelectionFor(bridge), [bridge]);
  const rowSourceWindows = useLatestRef(source.rowSourceWindows);
  const [eventSpan] = useState(() => new SelectionEventSpanRecord());
  // The child owns one bounded page. Its next page can replace both symbolic
  // Select All boundaries while the tracker still holds the original selection.
  const selectedPage = useRef<
    | {
        readonly selection: RowSelection;
        readonly drawnKeys: readonly string[];
        readonly windows: RowSourceWindows;
      }
    | undefined
  >(undefined);
  // Independent recipients can read one selected patch at the same time. Each one's
  // newest request supersedes its own work, and unmount abandons all three.
  const copies = useReadScope(selectionTracker, "clipboard");
  const settles = useReadScope(selectionTracker, "primary");
  const drafts = useReadScope(selectionTracker, "draft");
  const view = useContext(ViewDismissalsContext);
  useEffect(() => {
    const root = view?.root.current;
    if (!root) return;
    const focus = (event: FocusEvent): void => {
      if (!selectionTracker.selection) return;
      const line = findComposerRenderers()?.draftLineIn(root);
      if (line && event.target === line) selectionTracker.holdForDraftCopy(line);
    };
    const release = (): void => selectionTracker.holdForDraftCopy(undefined);
    root.addEventListener("focusin", focus, true);
    root.addEventListener("focusout", release, true);
    root.addEventListener("input", release, true);
    return () => {
      root.removeEventListener("focusin", focus, true);
      root.removeEventListener("focusout", release, true);
      root.removeEventListener("input", release, true);
      release();
    };
  }, [selectionTracker, view]);
  useEffect(
    () =>
      selectionTracker.subscribeToRecord(() => {
        const windows = rowSourceWindows.current;
        const selection = selectionTracker.selection;
        if (history === undefined) {
          selectedPage.current = selection && { selection, drawnKeys: selectedRowKeys(), windows };
          return;
        }
        const spanOf = rowSourceSpanReader(windows);
        eventSpan.note(selection, (rowKey) =>
          spanOf(
            readRunWindowEdgeKey(rowKey, windows.transcriptWindow.runGroupByHeaderKey)?.runGroup
              .key ?? rowKey,
          ),
        );
      }),
    [selectionTracker, rowSourceWindows, eventSpan, history, selectedRowKeys],
  );
  useEffect(() => {
    const sourceOf = (key: string): DrawnWindowSource | undefined =>
      selectionTracker.keptSourceOf(key) ?? drawnWindowSources.sourceOf(key);
    // The rows the log holds between the selection's ends, read where they are drawn now. A run's
    // rows its window cut may be let go, so a selection reaching an edge line is read back instead,
    // unless the copy is composed with no history, where the log holds every row.
    const takeHeldCopy = (signal: AbortSignal): RowSpanCopy | undefined => {
      const selection = selectionTracker.selection;
      const held = selectedPage.current;
      const page = history === undefined && held?.selection === selection ? held : undefined;
      const drawnKeys = page?.drawnKeys ?? selectedRowKeys();
      const windows = page?.windows ?? rowSourceWindows.current;
      if (selection === undefined || drawnKeys.length === 0 || !holdsEndsOf(selection)) {
        return undefined;
      }
      if (history !== undefined && hasRunWindowEdge(drawnKeys, windows.transcriptWindow)) {
        return undefined;
      }
      return {
        signal,
        selection,
        patches: capturePatches?.(signal),
        rowKeys: rowKeysWithRunWindowCuts(drawnKeys, windows.transcriptWindow, selection),
        unfurledWindow: windows.unfurledWindow,
        endRowElement: (rowKey) => selectionTracker.endRowElement(rowKey),
        drawnSourceOf: sourceOf,
      };
    };
    // A catch-up can leave a released stretch between two retained ends.
    const holdsEndsOf = (selection: RowSelection): boolean => {
      if (history === undefined) {
        return true;
      }
      const state = history.sessionStore.snapshot();
      if (
        (selection.start.at === "conversation-start" && state.transcriptHead.hasMore) ||
        (selection.end.at === "conversation-end" && state.transcriptTail.following !== "live")
      ) {
        return false;
      }
      if (state.releasedStretches.length === 0) return true;
      const span = selectedSpan(state);
      return (
        span !== undefined &&
        !state.releasedStretches.some(
          ({ lastHeldSequenceBefore }) =>
            lastHeldSequenceBefore >= span.start.sequence &&
            lastHeldSequenceBefore < span.end.sequence,
        )
      );
    };
    // Each end row as `endRowElement` draws it now, copied, and the sources its spacers name,
    // which a window scrolled away lets go, for a copy that waits.
    const keptEndRows = (
      selection: RowSelection,
      endRowElement: (rowKey: string) => Element | undefined,
    ): KeptEndRows => {
      const rows = new KeptEndRows();
      for (const boundary of [selection.start, selection.end]) {
        const rowKey = rowKeyOf(boundary);
        const endRow = rowKey === undefined ? undefined : endRowElement(rowKey);
        if (rowKey === undefined || endRow === undefined) {
          continue;
        }
        rows.keep(rowKey, endRow, sourceOf);
      }
      return rows;
    };
    const rowsOf = (copy: RowSpanCopy): ConversationCopyRows => ({
      signal: copy.signal,
      selection: copy.selection,
      rowKeys: copy.rowKeys,
      endRowElement: copy.endRowElement,
      rowText: (rowKey, fullBodyOf) =>
        rowText(rowKey, copy.unfurledWindow, fullBodyOf, copy.patches),
      rowBodyText: (rowKey, fullBodyOf) => rowBodyText(rowKey, copy.unfurledWindow, fullBodyOf),
      largeBodyRowIdOf: (rowKey) => largeBodyRowIdOf(rowKey, copy.unfurledWindow),
      fullBodyReads,
      drawnSourceOf: copy.drawnSourceOf,
      markdownWorker,
    });
    // A copy of rows drawn now, built at once when the slice taken now holds it all; otherwise the
    // rest is built in slices from its end rows copied now, as their drawing may change meanwhile.
    const buildHeldCopy = (copy: RowSpanCopy): CopyBuilding => {
      let { endRowElement, drawnSourceOf } = copy;
      const build = new ConversationCopyBuild(
        rowsOf({
          ...copy,
          endRowElement: (rowKey) => endRowElement(rowKey),
          drawnSourceOf: (sourceKey) => drawnSourceOf(sourceKey),
        }),
      );
      const firstSlice = build.buildWhile(startSlice());
      if (firstSlice.isBuilt) {
        return firstSlice;
      }
      const endRows = keptEndRows(copy.selection, copy.endRowElement);
      endRowElement = (rowKey) => endRows.elementOf(rowKey);
      drawnSourceOf = (sourceKey) => endRows.sourceOf(sourceKey);
      return { isBuilt: false, build };
    };
    const selectedSpan = (state: ReturnType<SessionStore["snapshot"]>, whole = false) =>
      eventSpan.readSpan(
        state.streamAfterCursor === undefined
          ? undefined
          : { sequence: state.cursor, cursor: state.streamAfterCursor },
        whole,
      );
    // Everything the read back needs is taken here, before anything waits.
    const takeHistoryCopy = (signal: AbortSignal, whole = false): HistoryCopy | undefined => {
      const selection = whole
        ? { start: CONVERSATION_START, end: CONVERSATION_END }
        : selectionTracker.selection;
      if (selection === undefined || history === undefined) {
        return undefined;
      }
      const state = history.sessionStore.snapshot();
      const span = selectedSpan(state, whole);
      if (span === undefined) {
        return undefined;
      }
      if (
        selection.start.at === "conversation-start" &&
        state.transcriptHead.hasMore &&
        state.transcriptHead.cursor === undefined
      ) {
        throw new Error("The start of the conversation is no longer available.");
      }
      return {
        selection,
        patches: capturePatches?.(signal),
        span,
        endRows: keptEndRows(selection, (rowKey) => selectionTracker.endRowElement(rowKey)),
        held: {
          events: state.transcript,
          headCursor: state.transcriptHead.hasMore ? state.transcriptHead.cursor : undefined,
          releasedStretches: state.releasedStretches,
        },
      };
    };
    // The copy's events read back, then its build over the windows the feed would draw them in;
    // `undefined` once a newer copy took over.
    const readBack = async (
      copy: HistoryCopy,
      readHistory: ConversationCopyHistory,
      round: ReadRound,
    ): Promise<ConversationCopyBuild | undefined> => {
      const events = await readSelectedEvents(copy.span, copy.held, {
        signal: round.signal,
        readPage: readHistory.readPage,
        sessionId: readHistory.sessionStore.sessionId,
        isCurrent: () => round.isCurrent,
      });
      if (events === undefined) {
        return undefined;
      }
      const windows = readHistory.deriveRowSourceWindows(events, copy.selection);
      const drawnKeys = windows.transcriptWindow.viewportRows.map((row) => row.key);
      const { start, end } = copy.selection;
      const first = start.at === "row" ? drawnKeys.indexOf(start.rowKey) : 0;
      const last = end.at === "row" ? drawnKeys.indexOf(end.rowKey) : drawnKeys.length - 1;
      if (first === -1 || last < first) {
        throw new Error("The rows read back do not hold the selection's ends.");
      }
      return new ConversationCopyBuild(
        rowsOf({
          signal: round.signal,
          selection: copy.selection,
          patches: copy.patches,
          rowKeys: rowKeysWithRunWindowCuts(
            drawnKeys.slice(first, last + 1),
            windows.transcriptWindow,
            copy.selection,
          ),
          unfurledWindow: windows.unfurledWindow,
          endRowElement: (rowKey) => copy.endRows.elementOf(rowKey),
          drawnSourceOf: (sourceKey) => copy.endRows.sourceOf(sourceKey),
        }),
      );
    };
    // The person hears that the copy failed; its cause goes to the window's diagnostics.
    const sayCopyFailed = (failure: unknown): void => {
      recordRejectedRequest(CONVERSATION_COPY_SOURCE, "copy-failed", failure);
      announce(COPY_OUTCOME_WORDS.failed, "assertive");
    };
    // Another control's newer copy also supersedes any history and full-body reads.
    const replace = (round: ReadRound): void => {
      if (round.isCurrent) copies.openRound();
    };
    // One write of both flavors once the worker has made the formatting; a copy holding a large
    // body or a long part writes its plain text first, once every row is read, then adds the
    // formatting beside it while the clipboard still holds that text. Each write lands only while
    // no newer copy, from any app, took the clipboard.
    const writeOnceBuilt = (finish: CopyFinish, round: ReadRound): Promise<void> =>
      copyOnceBuilt(
        bridge,
        ownerWindow,
        async (lateWrite, addFormatting) => {
          // How the plain text written first went.
          let textWrite: Promise<TextWriteOutcome> | undefined;
          const content = await finish((text) => {
            if (round.isCurrent) {
              textWrite = lateWrite({ text }).then(
                (isWritten): TextWriteOutcome => ({ outcome: isWritten ? "written" : "replaced" }),
                (failure: unknown): TextWriteOutcome => ({ outcome: "failed", failure }),
              );
            }
          });
          if (content === undefined || !round.isCurrent) {
            return;
          }
          if (textWrite === undefined) {
            await lateWrite(content);
            return;
          }
          // Main compares against the clipboard's text, so the formatting waits for it to land.
          const written = await textWrite;
          if (!round.isCurrent) return;
          if (written.outcome === "failed") {
            throw written.failure;
          }
          if (written.outcome === "written" && content.html !== undefined) {
            await addFormatting(content.html);
          }
        },
        undefined,
        round.signal,
        () => replace(round),
      );
    const copyRows = async (whole: boolean): Promise<void> => {
      const round = copies.openRound();
      const isCurrent = (): boolean => round.isCurrent;
      try {
        const heldCopy = whole ? undefined : takeHeldCopy(round.signal);
        if (heldCopy !== undefined) {
          const building = buildHeldCopy(heldCopy);
          if (!building.isBuilt) {
            await writeOnceBuilt(
              (onText) => building.build.finish(ownerWindow, isCurrent, onText),
              round,
            );
          } else if (building.content !== undefined) {
            await copyReadyContent(bridge, ownerWindow, building.content, round.signal, () =>
              replace(round),
            );
          }
          return;
        }
        const copy = takeHistoryCopy(round.signal, whole);
        if (copy === undefined || history === undefined) {
          throw new Error("The selected rows are no longer available.");
        }
        await writeOnceBuilt(async (onText) => {
          const build = await readBack(copy, history, round);
          const content = await build?.finish(ownerWindow, isCurrent, onText);
          if (whole && content === undefined && round.isCurrent) {
            throw new Error("The conversation has no text to copy.");
          }
          return content;
        }, round);
      } catch (failure: unknown) {
        if (!round.isCurrent) return;
        if (whole) throw failure;
        sayCopyFailed(failure);
      }
    };
    copyWhole.current = () => copyRows(true);
    const copySelection = (event: ClipboardEvent): void => {
      // Another conversation the selection crosses has written it.
      if (
        event.defaultPrevented ||
        hasSelectedInputText(ownerWindow.document.activeElement) ||
        selectionTracker.selection === undefined
      ) {
        return;
      }
      // A retained child selection may outlive both its held rows and the original page.
      // In that case report the failure instead of copying just what remains in the DOM.
      event.preventDefault();
      void copyRows(false);
    };
    // A settled selection's text, its large bodies read in full, read back where the log does not
    // hold its rows; only the newest settle's is put.
    const readSettledText = async (round: ReadRound): Promise<PiecedText | undefined> => {
      const isCurrent = (): boolean => round.isCurrent;
      const heldCopy = takeHeldCopy(round.signal);
      const historyCopy = heldCopy === undefined ? takeHistoryCopy(round.signal) : undefined;
      let text: PiecedText | undefined;
      if (heldCopy !== undefined) {
        const building = buildHeldCopy(heldCopy);
        text = building.isBuilt
          ? building.content?.text
          : await building.build.finishText(ownerWindow, isCurrent);
      } else if (historyCopy !== undefined && history !== undefined) {
        const build = await readBack(historyCopy, history, round);
        text = await build?.finishText(ownerWindow, isCurrent);
      }
      return isCurrent() ? text : undefined;
    };
    readSelection.current = async () => {
      const round = drafts.openRound();
      try {
        return (await readSettledText(round))?.text;
      } catch (failure: unknown) {
        if (round.isCurrent) sayCopyFailed(failure);
        return undefined;
      }
    };
    ownerWindow.document.addEventListener("copy", copySelection);
    const stopHearingSettles = selectionTracker.subscribeToSettledSelection(() => {
      const round = settles.openRound();
      primarySelection
        .takeSettledSelection(() => readSettledText(round), ownerWindow, round.signal)
        .catch((failure: unknown) => {
          if (round.isCurrent) sayCopyFailed(failure);
        });
    });
    return () => {
      readSelection.current = undefined;
      copyWhole.current = undefined;
      ownerWindow.document.removeEventListener("copy", copySelection);
      stopHearingSettles();
    };
  }, [
    bridge,
    announce,
    ownerWindow,
    primarySelection,
    selectionTracker,
    selectedRowKeys,
    rowText,
    capturePatches,
    rowBodyText,
    largeBodyRowIdOf,
    fullBodyReads,
    drawnWindowSources,
    history,
    rowSourceWindows,
    eventSpan,
    copies,
    drafts,
    settles,
  ]);
  return { readSelection: async () => await readSelection.current?.(), copyConversation };
}

/**
 * How a late copy's plain text, written first, went: written, replaced by a newer copy, or failed.
 */
type TextWriteOutcome =
  | { readonly outcome: "written" | "replaced" }
  | { readonly outcome: "failed"; readonly failure: unknown };
