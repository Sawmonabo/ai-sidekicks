// The find field, wired to the rows it searches and the scroll writer its walk jumps through:
// the walk that jumps to each match, and the close that hands focus back to the previous control. The find
// state itself is `useTranscriptFind.ts`; this holds only the wiring.

import { useContext, useCallback, useLayoutEffect, useRef } from "react";

import type { CommandId } from "@ai-sidekicks/contracts/command";
import { opensCommand, RunningCommandsContext } from "#renderer/store/session/commands.js";
import { encodeEventCursor } from "@ai-sidekicks/contracts/session/event-cursor";
import { getWindow } from "@floating-ui/utils/dom";
import type { FindStepDirection } from "#renderer/lib/find.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { TranscriptHistory } from "../../history/hooks/useTranscriptHistory.js";
import { useReadBackToMessage } from "./useMessageAnchorRowKey.js";
import { type SystemMessageReading } from "../../system-messages/classifier.js";
import { type TranscriptFindState, useTranscriptFind } from "../../find/hooks/useTranscriptFind.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";

/** Everything the find field needs, over one transcript. */
export interface TranscriptFindAndJump {
  /** The field's own state, also handed to the palette's acts. */
  readonly find: TranscriptFindState;
  readonly currentRow: string | undefined;
  readonly missingCursor: string | undefined;
  readonly onOpen: () => void;
  /** Walk to the next or previous match, opening what hides it and scrolling to it. */
  readonly onStep: (direction: FindStepDirection) => void;
  /** Put focus back where the field found it, or on the log when that control has gone. */
  readonly onClose: () => void;
  /** Whether the feed shows its rows, which the walk searches only once they are. */
  readonly areRowsShown: boolean;
}

/** Wire the find field to the rows it searches and the scroll writer it jumps through. */
export function useTranscriptFindAndJump(inputs: {
  readonly sessionStore: SessionStore;
  readonly history: TranscriptHistory | undefined;
  readonly rowKeyByEventId: ReadonlyMap<string, string>;
  readonly rowsByKey: ReadonlyMap<string, ProjectedTranscriptRow>;
  readonly childRunId?: string | undefined;
  readonly locate: (id: CommandId | undefined) => void;
  /** The unfurled window's system messages, whose line a match in one reads. */
  readonly systemMessageByRowId: ReadonlyMap<string, SystemMessageReading>;
  /** The system messages whose summary is open, which a match reads too. */
  readonly openedSummaryRowIds: ReadonlySet<string>;
  /** Every row the window holds, in log order, folded away or not. */
  readonly rows: readonly ProjectedTranscriptRow[];
  /** Whether the feed shows its rows. Until it does, nothing is found and no count is claimed. */
  readonly areRowsShown: boolean;
  readonly revealMatch: (row: ProjectedTranscriptRow) => void;
  /** Opens what hides a row; answers whether it was hidden. */
  readonly unfoldRow: (rowId: string) => boolean;
  /** The transcript's ONE scroll writer, which lands on a row its window let go. */
  readonly jumpToRow: (rowId: string) => void;
  readonly focusTranscriptViewport: () => void;
}): TranscriptFindAndJump {
  const { systemMessageByRowId, openedSummaryRowIds, areRowsShown } = inputs;
  const { unfoldRow, revealMatch, jumpToRow, focusTranscriptViewport } = inputs;

  const find = useTranscriptFind({
    sessionStore: inputs.sessionStore,
    indexed: inputs.history !== undefined,
    rows: inputs.rows,
    systemMessageByRowId,
    openedSummaryRowIds,
  });

  // A match a fold hid is landed on in the commit of the step that opened it, the first whose
  // viewport holds its row; the step's own render is that commit, so nothing lands later.
  const unfoldedMatchRowId = useRef<string | undefined>(undefined);
  useLayoutEffect(() => {
    const rowId = unfoldedMatchRowId.current;
    if (rowId !== undefined) {
      unfoldedMatchRowId.current = undefined;
      jumpToRow(rowId);
    }
  });

  const showRow = useCallback(
    (rowId: string) => {
      if (unfoldRow(rowId)) {
        unfoldedMatchRowId.current = rowId;
      } else {
        jumpToRow(rowId);
      }
    },
    [unfoldRow, jumpToRow],
  );

  const { childRunId, rows, locate } = inputs;
  const showCommand = useContext(RunningCommandsContext)?.show;
  useLayoutEffect(
    () =>
      showCommand?.subscribe((request) => {
        if (request.childRunId !== childRunId) return;
        const row =
          rows.find((candidate) => candidate.commandEnd?.commandId === request.command.commandId) ??
          rows.findLast((candidate) => opensCommand(candidate, request.command));
        locate(row === undefined ? request.command.commandId : undefined);
        if (row !== undefined) {
          showRow(row.id);
          focusTranscriptViewport();
        }
      }),
    [showCommand, childRunId, rows, showRow, focusTranscriptViewport, locate],
  );

  const { selected, refresh, open, close, isOpen } = find;
  const key = selected && (inputs.rowKeyByEventId.get(selected.rowId) ?? selected.rowId);
  const row = key === undefined ? undefined : inputs.rowsByKey.get(key);
  const currentRow = row?.id;
  const cursor =
    selected === undefined || find.isLocal ? undefined : encodeEventCursor(selected.sequence);
  const readBack = useReadBackToMessage(cursor, currentRow, inputs.history, selected);
  const missingCursor = readBack === "not-in-history" ? cursor : undefined;
  useLayoutEffect(() => {
    if (missingCursor !== undefined) refresh();
  }, [missingCursor, refresh]);

  // Keep a press distinct from the next, even when a one-match search wraps to the same row.
  const landed = useRef<typeof selected>(undefined);
  useLayoutEffect(() => {
    if (!areRowsShown || row === undefined || landed.current === selected) return;
    landed.current = selected;
    revealMatch(row);
    showRow(row.id);
  }, [areRowsShown, row, selected, revealMatch, showRow]);

  const owner = useOwnerWindow();
  const previous = useRef<HTMLElement | undefined>(undefined);
  const onOpen = useCallback(() => {
    if (!isOpen) {
      const { activeElement, body } = owner.document;
      previous.current =
        activeElement !== null &&
        activeElement !== body &&
        activeElement instanceof getWindow(activeElement).HTMLElement
          ? activeElement
          : undefined;
    }
    open();
  }, [isOpen, owner, open]);
  const onClose = useCallback(() => {
    if (!isOpen) return;
    close();
    if (previous.current?.isConnected) previous.current.focus({ preventScroll: true });
    else focusTranscriptViewport();
    previous.current = undefined;
  }, [isOpen, close, focusTranscriptViewport]);

  return {
    find,
    currentRow,
    missingCursor,
    onOpen,
    onStep: find.step,
    onClose,
    areRowsShown: areRowsShown && find.hasAnswer,
  };
}
