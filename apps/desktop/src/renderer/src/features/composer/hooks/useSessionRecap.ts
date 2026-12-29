import { USAGE_RECEIPT_EVENT_TYPES } from "@ai-sidekicks/contracts/transcript/operations";
import { useLayoutEffect, useMemo, useRef } from "react";
import type { EventCursor, SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionRecapText } from "@ai-sidekicks/contracts/session/recap";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { Clock, ScheduledHandle } from "#renderer/lib/clock.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStoreState } from "#renderer/store/session/state.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { documentReportsWindowFocus } from "#renderer/store/window/store.js";

/** Track a single absence, including time spent waiting for the current work to finish. */
export function useSessionRecap({
  bridge,
  frameStore,
  sessionStore,
  sessionId,
  idle,
}: SelectedConversation): {
  readonly recap: SessionRecapText | undefined;
  readonly dismiss: () => void;
} {
  const clock = useClock();
  const owner = useOwnerWindow();
  const focused = useWindowStore(frameStore, (state) => state.isWindowFocused);
  const subject = useMemo(() => ({ bridge, sessionStore }), [bridge, sessionStore]);
  const dismissed = sessionStore.heldValues.valueOf(DISMISSED, () => ({
    cursor: undefined,
    turnCursor: undefined,
  }));
  // Keep just the dismissed positions through navigation, never the summary text.
  const { value, publish } = useSubjectScopedState<SessionRecapText | null | undefined>(
    subject,
    sessionId,
    () =>
      dismissed.cursor && dismissed.cursor === recapCursor(sessionStore.snapshot())
        ? null
        : undefined,
  );
  const visit = useRef<{ subject: typeof subject; awaySince?: string }>(undefined);
  useLayoutEffect(() => {
    if (focused) visit.current = { subject };
    const last = visit.current;
    if (!last || last.subject !== subject) return;
    if (!focused) last.awaySince ??= new Date(clock.now()).toISOString();
    const awaySince = last.awaySince;
    if (value === undefined && (!idle || !awaySince)) return;

    const start = (cursor: EventCursor | undefined) => {
      if (!cursor || !awaySince || !idle || value !== undefined) return;
      return requestRecap(
        subject,
        clock,
        sessionId,
        awaySince,
        () =>
          !frameStore.getState().isWindowFocused &&
          !documentReportsWindowFocus(owner.document) &&
          frameStore.activeSessionId === sessionId &&
          !sessionStore.sentMessages.isSending,
        (recap) => {
          // While this view was closed, usage alone may have advanced the stream.
          if (recap.turnCursor === dismissed.turnCursor) {
            dismissed.cursor = recapCursor(sessionStore.snapshot());
            publish(null);
          } else publish(recap);
        },
      );
    };
    let stop = start(recapCursor(sessionStore.snapshot()));
    const release = sessionStore.readable.subscribe((next, previous) => {
      const cursor = recapCursor(next);
      const before = recapCursor(previous);
      if (before === cursor) return;
      // Auxiliary generation can itself post usage. Check the whole admitted batch,
      // including arrivals beyond a detached tail, so a mixed batch still invalidates it.
      if (
        before &&
        cursor &&
        next.lastAdmittedEvents !== previous.lastAdmittedEvents &&
        next.lastAdmittedEvents.length > 0 &&
        next.lastAdmittedEvents.every(({ kind }) =>
          USAGE_RECEIPT_EVENT_TYPES.some((event) => event === kind),
        )
      ) {
        if (dismissed.cursor === before) dismissed.cursor = cursor;
        return;
      }
      stop?.();
      publish(undefined);
      stop = start(cursor);
    });
    return () => {
      release();
      stop?.();
    };
  }, [
    clock,
    dismissed,
    focused,
    frameStore,
    idle,
    owner,
    publish,
    sessionId,
    sessionStore,
    subject,
    value,
  ]);

  return {
    recap: focused && idle && value ? value : undefined,
    dismiss: () => {
      dismissed.cursor = recapCursor(sessionStore.snapshot());
      dismissed.turnCursor = value?.turnCursor;
      publish(null);
    },
  };
}

type SelectedConversation = Pick<ComposerProps, "bridge" | "frameStore" | "sessionStore"> & {
  readonly idle: boolean;
  readonly sessionId: SessionId;
};

const DISMISSED = new HeldValueKey<{
  cursor: EventCursor | undefined;
  turnCursor: EventCursor | undefined;
}>();

function recapCursor(state: SessionStoreState): EventCursor | undefined {
  return state.initialized && !state.degradedCause && !state.isReplaying && !state.lastReadFailed
    ? state.streamAfterCursor
    : undefined;
}

// The service owns provider eligibility and timing. Only a returned deadline arms another check.
function requestRecap(
  { bridge, sessionStore }: Pick<ComposerProps, "bridge" | "sessionStore">,
  clock: Clock,
  sessionId: SessionId,
  awaySince: string,
  stillAway: () => boolean,
  publish: (recap: SessionRecapText) => void,
): () => void {
  const controller = new AbortController();
  const { signal } = controller;
  let wake: ScheduledHandle | undefined;
  const check = async (): Promise<void> => {
    const cursor = recapCursor(sessionStore.snapshot());
    if (!cursor || signal.aborted || !stillAway()) return;
    const reply = await callDaemon(
      bridge,
      "session.recap",
      { sessionId, cursor, awaySince },
      { signal },
    );
    if (signal.aborted || !stillAway() || reply.status !== "served") return;
    const { recap, checkAfterMs } = reply.value;
    if (recap) publish(recap);
    else if (checkAfterMs !== null) wake = clock.scheduleTimeout(() => void check(), checkAfterMs);
  };
  queueMicrotask(() => void check());
  return () => {
    controller.abort();
    if (wake !== undefined) clock.cancel(wake);
  };
}
