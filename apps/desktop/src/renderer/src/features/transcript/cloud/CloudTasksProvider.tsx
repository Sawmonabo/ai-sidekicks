import { createContext, useMemo } from "react";
import type { CloudTaskSubscribeFrame, CloudTaskView } from "@ai-sidekicks/contracts/cloud";
import { CLOUD_TASK_STREAM } from "#shared/daemon/streams.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { SharedFeeds, type Feed } from "#renderer/store/shared-feed.js";

interface CloudTasks {
  readonly tasks: ReadonlyMap<string, CloudTaskView>;
  readonly refusal: Refusal | undefined;
}

const TASKS = new HeldValueKey<Feed<CloudTasks>>();

/** Only messages that started cloud work hold a reader. Each frame replaces the whole set. */
export const cloudTaskFeeds: SharedFeeds<CloudTasks, CloudTasks> = new SharedFeeds<
  CloudTasks,
  CloudTasks
>({
  initial: { tasks: new Map(), refusal: undefined },
  open: () => (_state, frame) => frame,
});

interface CloudTaskActions {
  readonly feed: Feed<CloudTasks>;
  readonly window: WindowStore;
}

/** The review destination and the shared feed visible to the task's own row. */
export const CloudTasksContext: React.Context<CloudTaskActions | undefined> = createContext<
  CloudTaskActions | undefined
>(undefined);

/** All transcript panes on this session share one subscription while cloud rows are visible. */
export function CloudTasksProvider({
  session,
  frameStore,
  children,
}: {
  readonly session: SessionStore | undefined;
  readonly frameStore: WindowStore;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const context = useMemo(() => {
    if (session === undefined) {
      return undefined;
    }
    const feed = session.heldValues.valueOf(TASKS, () => (onFrame) => {
      let tasks: ReadonlyMap<string, CloudTaskView> = new Map();
      return openReopeningSubscription({
        signal: bridge.transportReconnect,
        subject: CLOUD_TASK_STREAM,
        clock,
        firstOpenFailure: "refuseAndRetry",
        open: (deliver, onEnded) =>
          bridge.daemon.subscribe(
            CLOUD_TASK_STREAM,
            { sessionId: heldIdAsWireId(session.sessionId) },
            deliver,
            onEnded,
          ),
        onFrame: (payload) => {
          const frame = payload as CloudTaskSubscribeFrame;
          tasks = new Map(frame.tasks.map((view) => [view.task.taskId, view]));
          onFrame({ tasks, refusal: undefined });
        },
        onReopenRefusal: (refusal) => onFrame({ tasks, refusal }),
      });
    });
    return { feed, window: frameStore };
  }, [bridge, session, clock, frameStore]);
  return <CloudTasksContext value={context}>{children}</CloudTasksContext>;
}
