import { useCallback, useEffect, useSyncExternalStore } from "react";
import type {
  ApprovalListResponse,
  ApprovalProjectionRow,
  ApprovalRequestId,
} from "@ai-sidekicks/contracts/approval";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { Clock } from "#renderer/lib/clock.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { cardRead, type CardBatch } from "#renderer/components/AnsweredOn/reading.js";
import type { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import {
  NO_TRIGGERING_EVENT_KINDS,
  requestReadOnWindowFocus,
} from "#renderer/store/reads/triggers.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { APPROVAL_EVENT_KINDS } from "#renderer/store/session/waiting-on-person/states.js";
import { SharedFeed } from "#renderer/store/shared-feed.js";
import { approvalAnswersFor } from "../answers.js";

interface PendingList {
  readonly read: PushDrivenRead<CardBatch<readonly ApprovalProjectionRow[]>>;
  readonly retry?: () => void;
}

interface ApprovalList extends PendingList {
  readonly holdFailure: (id: string, dismiss: () => void) => () => void;
}

const LIST = new HeldValueKey<SharedFeed<PendingList, PendingList | undefined>>();

/** Scratch and session views can be on screen at once. Only their shared reading retires asks. */
export function usePendingApprovals(
  bridge: PlatformBridge,
  session: SessionStore | undefined,
  id: SessionId | undefined,
): ApprovalList | undefined {
  const clock = useClock();
  const owner = useOwnerWindow();
  const feed =
    session && id !== undefined
      ? session.heldValues.valueOf(LIST, () =>
          pendingFeed(bridge, session, id, clock.withFrames({})),
        )
      : undefined;
  const subscribe = useCallback(
    (listener: () => void) => feed?.watch(listener) ?? (() => undefined),
    [feed],
  );
  const current = useSyncExternalStore(subscribe, () => feed?.state);
  const read = current?.read;
  useEffect(() => {
    if (read === undefined) return;
    return requestReadOnWindowFocus(
      {
        triggeringEventKinds: NO_TRIGGERING_EVENT_KINDS,
        requestRead: (reason) => read.refresh(reason),
      },
      owner,
    );
  }, [owner, read]);
  if (!current || !feed || !session) return undefined;
  return {
    ...current,
    holdFailure: (requestId, dismiss) => {
      // Keep the same repair and reconnect signals if the card leaves before the notice does.
      const release = feed.watch(() => undefined);
      const forget = approvalAnswersFor(session).holdCommandFailure(requestId, dismiss);
      return () => {
        forget();
        release();
      };
    },
  };
}

function pendingFeed(
  bridge: PlatformBridge,
  session: SessionStore,
  sessionId: SessionId,
  clock: Clock,
): SharedFeed<PendingList, PendingList | undefined> {
  return new SharedFeed<PendingList, PendingList | undefined>(
    (publish) => {
      const answers = approvalAnswersFor(session);
      const read = cardRead<readonly ApprovalProjectionRow[]>(bridge, {
        clock,
        origin: "pending-approvals",
        shouldRetryFailedReads: true,
        isPartlyFailed: () => answers.cards.hasMissedAnswers,
        read: async (signal) => {
          let afterCursor: ApprovalRequestId | undefined;
          const pending: ApprovalProjectionRow[] = [];
          do {
            const page: ApprovalListResponse = unwrapDaemonReply(
              await callDaemon(
                bridge,
                "approval.list",
                {
                  sessionId,
                  state: "pending",
                  ...(afterCursor === undefined ? {} : { afterCursor }),
                },
                { signal },
              ),
            );
            pending.push(...page.approvals);
            afterCursor = page.nextCursor;
          } while (afterCursor !== undefined);
          if (answers.cards.hasMissedAnswers)
            await answers.cards.recover(bridge, sessionId, signal);
          return pending;
        },
        subscribe: (refresh) =>
          subscribeToSessionEventKinds(
            session,
            APPROVAL_EVENT_KINDS,
            () => {
              answers.reconcile(undefined);
              refresh();
            },
            answers.cards.admit,
          ),
      });
      let settled = answers.snapshot().settled;
      const stopAnswers = answers.subscribe(() => {
        const next = answers.snapshot().settled;
        const added = next.size > settled.size;
        settled = next;
        if (added) read.refresh("terminal-event");
      });
      const stopRead = read.onChange(() => {
        const { state } = read;
        if (state.kind === "loaded") answers.reconcile(state.value.result);
        // A disappeared ask can dismiss the notice that was this read's last watcher.
        if (read.isDisposed) return;
        if (state.kind !== "failed" || state.retryStanding !== "spent") {
          publish({ read });
          return;
        }
        let requested = false;
        publish({
          read,
          retry: () => {
            if (requested || read.isDisposed || read.state !== state) return;
            requested = true;
            publish({ read });
            read.refresh("user-request");
          },
        });
      });
      const stopReconnect = bridge.transportReconnect.subscribe(() => read.refresh("reconnect"));
      // The opening snapshot can contain an ask newer than the first list. The live tail starts
      // after that snapshot and will not replay the request.
      const stopOpening: (() => void) | undefined = session.snapshot().initialized
        ? undefined
        : session.readable.subscribe((state) => {
            if (!state.initialized) return;
            stopOpening?.();
            read.refresh("terminal-event");
          });
      publish({ read });
      read.start();
      return () => {
        stopOpening?.();
        stopReconnect();
        stopRead();
        stopAnswers();
        read.dispose();
      };
    },
    { initial: undefined, open: () => (_, next) => next },
  );
}
