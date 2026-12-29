import { useEffect, useLayoutEffect, useMemo, useRef } from "react";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import { RUN_INITIAL_STATE } from "@ai-sidekicks/contracts/run/state";
import { runStateOfEventType } from "@ai-sidekicks/contracts/transcript/run-facts";
import { decodeEventCursor } from "@ai-sidekicks/contracts/session/event-cursor";
import { TRANSCRIPT_READ_LIMIT_MAX } from "@ai-sidekicks/contracts/transcript/limits";
import { USER_MESSAGE_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/operations";
import {
  appendTranscriptChange,
  childTranscriptRow,
} from "#renderer/store/session/apply/streamed-rows.js";
import { isRunSettled } from "#renderer/lib/run-state.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { isRepairEdge } from "#renderer/store/reads/triggers.js";
import {
  payloadOf,
  type ProjectedSessionEvent,
} from "#renderer/store/session/entities/vocabulary.js";
import {
  CLOSED_WINDOW_EDGE,
  streamCatchUpBetween,
  type SessionCatchUp,
  type SessionStoreState,
} from "#renderer/store/session/state.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { ChildRunDisclosure, ChildRunExpansion } from "../child-run-expansion.js";

/** One page of the child's record and the stream since it was read, even off the lead's tail. */
export function useChildTranscript(
  parent: SessionStore,
  child: ChildRunLink,
  disclosure: ChildRunDisclosure,
  page: ChildRunExpansion,
  isLatestRun: boolean,
): { readonly sessionStore: SessionStore; readonly liveStart: string | undefined } {
  const { childHandle, childRunId } = child;
  const isNative = child.kind === "providerChild";
  // Like a page, the stream files agent-only reports with the newest run of that agent.
  const agentId = isLatestRun && child.kind === "run" ? child.agentId : undefined;
  const { readPage } = disclosure;
  const store = useMemo(() => parent.childStore(childHandle), [parent, childHandle]);

  useLayoutEffect(() => {
    store.sentMessages.openView();
    return () => store.sentMessages.closeView();
  }, [store]);

  // Rejoin even when the lead was reading earlier pages while this child was out of view.
  const opened = useRef<string | undefined>(undefined);
  useEffect(() => {
    const rejoining = opened.current !== childRunId;
    opened.current = childRunId;
    const current = parent.snapshot();
    const joined =
      page.joinedThrough === undefined ? undefined : decodeEventCursor(page.joinedThrough);
    const gap =
      joined !== undefined &&
      (current.transcriptTail.following !== "live" ||
        (current.transcript[0]?.sequence ?? current.cursor) > joined + 1 ||
        current.releasedStretches.length > 0);
    // An earlier page keeps its place, but a message on it may have left the queue.
    const stale = page.hasUnreadEntries
      ? joined !== undefined &&
        current.cursor > joined &&
        page.entries.some(
          (row) => payloadOf(row, USER_MESSAGE_EVENT_TYPE)?.queueItemId !== undefined,
        )
      : gap;
    if (page.status === "summarized" || (rejoining && stale && page.status === "expanded")) {
      readPage(childRunId, page.afterCursor);
    }
  }, [page, parent, readPage, childRunId]);

  useLayoutEffect(() => {
    const ownRuns = new Set([childRunId, ...page.earlierRunIds]);
    const belongs = (
      event: ProjectedSessionEvent,
      held: readonly ProjectedSessionEvent[],
    ): boolean => {
      // Admission names the receiving run. Edits and removals have no run stamp.
      // Follow the original send's identity without changing the event's attribution.
      const outcome =
        payloadOf(event, "agent.queueItem.admitted") ??
        payloadOf(event, "agent.queueItem.canceled") ??
        payloadOf(event, "agent.queueItem.superseded");
      if (outcome) {
        const { queueItemId } = outcome;
        if (
          held.some((row) => payloadOf(row, USER_MESSAGE_EVENT_TYPE)?.queueItemId === queueItemId)
        )
          return true;
        if (page.hasUnreadEntries || (!isNative && agentId === undefined)) return false;
        return store.sentMessages
          .snapshot()
          .some(
            (send) =>
              send.kind === "sent" &&
              (send.queueItemId === queueItemId || send.editOf === queueItemId),
          );
      }
      if (page.hasUnreadEntries) return false;
      const returned = payloadOf(event, "agent.queueItem.handedBack");
      if (returned)
        return (
          returned.childHandle === childHandle &&
          returned.runId !== undefined &&
          ownRuns.has(returned.runId)
        );
      const start = payloadOf(event, "agent.run.queued");
      if (isNative && start?.providerChild?.childHandle === childHandle) ownRuns.add(start.runId);
      if (event.runStamp && ownRuns.has(event.runStamp.runId)) return true;
      // Only a creation or correction can place a nested child here. The stream
      // also sends summaries with its private messages and tool calls.
      const parentId = start
        ? (event.childRunSummary?.parentRunId ?? start.parentRunId)
        : payloadOf(event, "agent.run.parentCorrected")?.parentRunId;
      if (parentId !== undefined && ownRuns.has(parentId)) return true;
      if (event.runStamp !== undefined || agentId === undefined) return false;
      if (event.payload?.["agentId"] !== agentId) return false;
      if (event.kind === "session.goal.updated" || event.kind === "session.goal.cleared") {
        return true;
      }
      const notice = payloadOf(event, "session.notice.posted");
      return (
        notice?.kind === "settingsIgnored" ||
        notice?.kind === "goalRead" ||
        notice?.kind === "goalNotMet" ||
        notice?.kind === "goalCheckUnfinished"
      );
    };
    const readThrough =
      page.joinedThrough === undefined ? -1 : decodeEventCursor(page.joinedThrough);
    let events = page.entries;
    // A fragment can advance a row that began inside the page. Compare its own watermark
    // with the page, not just the creation event's sequence.
    const append = (arrivals: readonly ProjectedSessionEvent[]): boolean => {
      let next: ProjectedSessionEvent[] | undefined;
      const through = Math.max(readThrough, events.at(-1)?.sequence ?? -1);
      for (const event of arrivals) {
        if ((event.joinedThrough ?? event.sequence) <= through || !belongs(event, next ?? events))
          continue;
        if (event.joinedThrough !== undefined) {
          const index = (next ?? events).findLastIndex((row) => row.id === event.id);
          const held = (next ?? events)[index];
          if ((held?.joinedThrough ?? -1) >= event.joinedThrough) continue;
          next ??= [...events];
          if (held !== undefined) next[index] = childTranscriptRow(event, childRunId);
          else if (event.sequence > through) next.push(childTranscriptRow(event, childRunId));
        } else {
          next ??= [...events];
          appendTranscriptChange(next, event, childRunId);
        }
      }
      if (next === undefined) return false;
      // Only a held send's own outcome may join an earlier page. Keep that page's first row.
      events = page.hasUnreadEntries ? next : next.slice(-TRANSCRIPT_READ_LIMIT_MAX);
      return true;
    };
    append(store.snapshot().transcript);
    const update = (
      state: SessionStoreState,
      arrivals: readonly ProjectedSessionEvent[],
      catchUp?: SessionCatchUp,
    ): void => {
      if (state.shape === undefined) return;
      const changed = append(arrivals);
      if (!store.snapshot().initialized) {
        store.initialize({
          shape: state.shape,
          entities: [],
          transcript: events,
          standingEvents: state.standingEvents,
          streamAfterCursor: state.streamAfterCursor,
          ...(events.length === 0 ? {} : { cursor: events.at(-1)!.sequence }),
        });
      } else if (
        changed ||
        arrivals === state.transcript ||
        (catchUp?.reachedHead && store.snapshot().streamCatchUp?.reachedHead === false)
      ) {
        // A boundary can finish the child's earlier batch without another event of its own.
        store.replaceWithLogEndPage("end", { events, runs: [], edge: CLOSED_WINDOW_EDGE }, catchUp);
      }
    };
    const current = parent.snapshot();
    update(current, current.transcript);
    update(current, current.lastAdmittedEvents);
    return parent.readable.subscribe((state, previous) => {
      if (isRepairEdge(previous.degradedCause, state.degradedCause)) {
        readPage(
          childRunId,
          page.status === "expand-failed" ? page.retryAfterCursor : page.afterCursor,
        );
      }
      const catchUp = streamCatchUpBetween(previous, state);
      if (!previous.initialized && state.initialized) {
        update(state, state.transcript);
      } else if (state.lastAdmittedEvents !== previous.lastAdmittedEvents || catchUp) {
        update(state, state.lastAdmittedEvents, catchUp);
      }
    });
  }, [parent, store, childRunId, childHandle, isNative, agentId, page, readPage]);
  // A failed first page can still open a finished child's live document. Require the full
  // stretch, from its own creation through the reported end, within the held window.
  const mayUseLive = page.status === "expand-failed" && page.entries.length === 0;
  const isContinuous = useSessionStore(
    parent,
    (state) =>
      mayUseLive &&
      state.degradedCause === undefined &&
      state.releasedStretches.length === 0 &&
      state.transcriptTail.following === "live",
  );
  const liveStart = useSessionStore(store, ({ transcript }) => {
    if (!isContinuous || !isRunSettled(child.state)) return undefined;
    const start = transcript.find((event) => event.runStamp?.runId === childRunId);
    if (start === undefined || runStateOfEventType(start.kind) !== RUN_INITIAL_STATE) {
      return undefined;
    }
    const end = transcript.findLast(
      (event) =>
        event.runStamp?.runId === childRunId && runStateOfEventType(event.kind) !== undefined,
    );
    return end !== undefined && runStateOfEventType(end.kind) === child.state
      ? start.cursor
      : undefined;
  });
  return { sessionStore: store, liveStart };
}
