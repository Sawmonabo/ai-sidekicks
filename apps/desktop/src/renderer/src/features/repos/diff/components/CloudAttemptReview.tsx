import { RefusalError, refuse } from "#renderer/lib/refusal/contract.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { CloudTaskComparisonRef } from "#renderer/routing/panes/address.js";
import { readCloudTaskDiff } from "#renderer/services/daemon/session/cloud-task-diff.js";
import { unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { ReviewView } from "../history.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { parseAttemptPatch } from "../patch-parse.js";
import { ComparisonChanges } from "./ComparisonChanges.js";

/** The provider's own diff of one cloud attempt, opened without applying it to the checkout. */
export function CloudAttemptReview({
  view,
  session,
  task,
}: {
  readonly view: ReviewView;
  readonly session: SessionStore;
  readonly task: CloudTaskComparisonRef;
}): React.JSX.Element {
  const clock = useClock();
  const { bridge } = view;
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    session,
    JSON.stringify(task),
    () =>
      new PushDrivenRead({
        clock,
        origin: "cloud-attempt-diff",
        subscribe: () => () => undefined,
        read: async (signal, reasons) => {
          const saved = reasons.includes("subscribe")
            ? view.restoredReview?.takeCloud?.(
                bridge.transportReconnect.connection,
                session.sessionId,
                task,
              )
            : undefined;
          const result = saved
            ? { status: "served" as const, value: saved }
            : await readCloudTaskDiff(bridge, session, task, signal);
          if (!result) {
            throw new RefusalError(
              refuse("cloud-attempt-diff", "task-missing", "Cloud task not found"),
            );
          }
          const reply = unwrapDaemonReply(result);
          return parseAttemptPatch(reply.diff, {
            baseRef: "Cloud task",
            headRef: `Attempt ${formatCount(reply.attempt)}`,
          });
        },
      }),
  );
  return (
    <ComparisonChanges
      view={view}
      source={task}
      state={state}
      readAgain={() => read.refresh("user-request")}
      empty="This attempt changed no files"
    />
  );
}
