// The row a link to a message lands on. The link names the message by its event cursor, which the
// store's log carries on every event, streamed or read back. A message outside the window is
// reached by asking the daemon for the page around it, which takes the window's place; one a fold
// hides has its run group opened and its long run's window moved onto it first, once, so the row
// is drawn rather than hidden under a header or past an edge line. An event the feed draws nothing
// for lands on the first row after it the feed does draw, and a message this window sent lands on
// the row drawn under its send's key.

import { useEffect, useMemo, useRef, useState } from "react";

import type { EventCursor } from "@ai-sidekicks/contracts/session/id";

import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import {
  type ProjectedSessionEvent,
  type ProjectedTranscriptRow,
} from "#renderer/store/session/entities/vocabulary.js";
import { type SessionStore } from "#renderer/store/session/store.js";
import { type SessionStoreState } from "#renderer/store/session/state.js";
import { type TranscriptHistory } from "../../history/hooks/useTranscriptHistory.js";
import { type TranscriptWindowModel } from "../../window/transcript-window.js";
import { type MessageReadBack } from "../../viewport/landing.js";

/** What the landing row is looked up in. */
export interface MessageAnchorRowKeyInputs {
  readonly sessionStore: SessionStore;
  /** The cursor of the message to land on, or `undefined` for an ordinary open. */
  readonly messageAnchorCursor: string | undefined;
  /** An explicit press can name the very same cursor again after the row left. */
  readonly messageVisit?: object | undefined;
  /** The history the page around a message outside the window is read through, if any. */
  readonly history: TranscriptHistory | undefined;
  /** The key a log event drawn under a send's key is drawn under, by the event's id. */
  readonly rowKeyByEventId: ReadonlyMap<string, string>;
  /** Every row of every run group, before any fold. */
  readonly unfurledWindow: TranscriptWindowModel;
  /** The window the viewport draws: folded by run group, its lists holding only drawn rows. */
  readonly transcriptWindow: TranscriptWindowModel;
  /** Whether the feed draws a row at all. */
  readonly drawsRow: (row: ProjectedTranscriptRow) => boolean;
  /**
   * Opens what hides a row: its folded run group, and its long run's window where that stops short
   * of it. Answers whether the row was hidden.
   */
  readonly unfoldRow: (rowId: string) => boolean;
}

/** Where a link to a message stands: the row it lands on, and how reading back toward it goes. */
export interface MessageAnchorLanding {
  /**
   * The key of the drawn row the message cursor names, or `undefined` while there is none: no
   * cursor, or a cursor the log does not hold (yet, or at all).
   */
  readonly landingRowKey: string | undefined;
  /** The reading back toward a message the log lacks, or `undefined` when none is owed. */
  readonly readBack: MessageReadBack | undefined;
}

/**
 * The row a link to a message lands on. An event the feed draws nothing for lands on the next
 * drawn row after it in log order, else the one before it. While the log lacks the event, this
 * asks once for the page around it; a row the daemon no longer holds reads as not in history.
 */
export function useMessageAnchorRowKey(inputs: MessageAnchorRowKeyInputs): MessageAnchorLanding {
  const { sessionStore, messageAnchorCursor, unfurledWindow, transcriptWindow, drawsRow } = inputs;
  // The log's oldest event moves when the log is first read and when a page lands before it, and
  // its newest past a let-go tail when a page lands after it: the only times a message the log
  // lacked can arrive. Keyed on them, the lookup runs then and not on every streamed append.
  const oldestEvent = useSessionStore(sessionStore, selectOldestEvent);
  const newestDetachedEvent = useSessionStore(sessionStore, selectNewestDetachedEvent);
  const { visit, eventId } = useMemo(
    () => ({
      visit: inputs.messageVisit ?? messageAnchorCursor,
      eventId:
        messageAnchorCursor === undefined || oldestEvent === undefined
          ? undefined
          : sessionStore.readable
              .getState()
              .transcript.find((event) => event.cursor === messageAnchorCursor)?.id,
    }),
    [sessionStore, messageAnchorCursor, inputs.messageVisit, oldestEvent, newestDetachedEvent],
  );
  const readBack = useReadBackToMessage(messageAnchorCursor, eventId, inputs.history, visit);
  // One lookup: a message sent from this window is drawn under its send's key.
  const rowKey =
    eventId === undefined ? undefined : (inputs.rowKeyByEventId.get(eventId) ?? eventId);

  const landingRowKey = useMemo(
    () => landingRowKeyFor(rowKey, unfurledWindow, transcriptWindow, drawsRow),
    [rowKey, unfurledWindow, transcriptWindow, drawsRow],
  );

  // Settled once per link, when it has a drawn row to land on, and what hid the row is opened at
  // most once before that, so a reader who folds the group afterwards is not overruled on the
  // next append.
  const unfoldRow = inputs.unfoldRow;
  const settledVisit = useRef<typeof visit>(undefined);
  const unfoldedVisit = useRef<typeof visit>(undefined);
  useEffect(() => {
    if (messageAnchorCursor === undefined || settledVisit.current === visit) {
      return;
    }
    if (landingRowKey !== undefined) {
      settledVisit.current = visit;
      return;
    }
    if (rowKey !== undefined && unfoldedVisit.current !== visit && unfoldRow(rowKey)) {
      unfoldedVisit.current = visit;
    }
  }, [landingRowKey, rowKey, messageAnchorCursor, visit, unfoldRow]);

  return { landingRowKey, readBack };
}

/**
 * Asks once per link for the page around the linked message while the log lacks it, as soon as no
 * other history read is under way. A failed read stands on the session's catch-up line, which
 * sends it again. Once the message is found the reading back is over for that link, so a row that
 * later leaves the log is not chased back. Answers how the reading back stands: `not-in-history`
 * once the daemon holds no row at the cursor, or `undefined` when none is owed.
 */
export function useReadBackToMessage(
  messageAnchorCursor: string | undefined,
  eventId: string | undefined,
  history: TranscriptHistory | undefined,
  visit: object | string | undefined = messageAnchorCursor,
): MessageReadBack | undefined {
  const [reached, setReached] = useState<typeof visit>(undefined);
  const asked = useRef<typeof visit>(undefined);
  // Keyed on the history object, which is new whenever a read ends, so a link that waited on
  // another read asks as soon as that one is over.
  useEffect(() => {
    if (messageAnchorCursor === undefined || reached === visit) {
      return;
    }
    if (eventId !== undefined) {
      setReached(visit);
      return;
    }
    if (
      history !== undefined &&
      asked.current !== visit &&
      history.readAroundRow(messageAnchorCursor as EventCursor)
    ) {
      asked.current = visit;
    }
  }, [messageAnchorCursor, visit, reached, eventId, history]);
  if (
    messageAnchorCursor === undefined ||
    reached === visit ||
    eventId !== undefined ||
    history === undefined
  ) {
    return undefined;
  }
  return history.state.missingRowCursor === messageAnchorCursor ? "not-in-history" : "reading-back";
}

/**
 * The drawn row a link to `rowKey` lands on: that row when the feed draws it, else the next drawn
 * row after it in log order, else the one before it. `undefined` while the fold hides the row or
 * the window does not hold it. The walk runs only for a row the feed draws nothing for.
 */
function landingRowKeyFor(
  rowKey: string | undefined,
  unfurledWindow: TranscriptWindowModel,
  transcriptWindow: TranscriptWindowModel,
  drawsRow: (row: ProjectedTranscriptRow) => boolean,
): string | undefined {
  // `rowsByKey` still joins a row the feed draws nothing for, so it says only what the fold kept.
  const row = rowKey === undefined ? undefined : transcriptWindow.rowsByKey.get(rowKey);
  if (row === undefined) {
    return undefined;
  }
  if (drawsRow(row)) {
    return row.id;
  }
  const isOnScreen = (candidate: ProjectedTranscriptRow): boolean =>
    transcriptWindow.rowsByKey.has(candidate.id) && drawsRow(candidate);
  const logRows = unfurledWindow.rows;
  const position = logRows.findIndex((candidate) => candidate.id === row.id);
  for (let after = position + 1; after < logRows.length; after += 1) {
    const candidate = logRows[after];
    if (candidate !== undefined && isOnScreen(candidate)) {
      return candidate.id;
    }
  }
  for (let before = position - 1; before >= 0; before -= 1) {
    const candidate = logRows[before];
    if (candidate !== undefined && isOnScreen(candidate)) {
      return candidate.id;
    }
  }
  return undefined;
}

function selectOldestEvent(state: SessionStoreState): ProjectedSessionEvent | undefined {
  return state.transcript[0];
}

// Only past a let-go tail, so a streamed append to a live tail changes nothing.
function selectNewestDetachedEvent(state: SessionStoreState): ProjectedSessionEvent | undefined {
  return state.transcriptTail.following === "detached" ? state.transcript.at(-1) : undefined;
}
