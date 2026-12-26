import { USER_MESSAGE_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/operations";
import { RefusalError, refuse } from "#renderer/lib/refusal/contract.js";
import { cloudTaskLinkOf } from "#renderer/store/session/events/wire-payload.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { CloudTaskComparisonRef } from "#renderer/routing/panes/address.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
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
        read: async (signal) => {
          const held = session.snapshot().transcript.find((event) => event.cursor === task.id);
          let link =
            held?.kind === USER_MESSAGE_EVENT_TYPE && held.payload !== undefined
              ? cloudTaskLinkOf(held.payload)
              : undefined;
          if (held === undefined) {
            // A restored layout can point beyond the live window. Read only the anchored row.
            const page = unwrapDaemonReply(
              await callDaemon(
                bridge,
                "transcript.read",
                {
                  sessionId: heldIdAsWireId(session.sessionId),
                  aroundCursor: heldIdAsWireId(task.id),
                  limit: 1,
                },
                { signal },
              ),
            );
            const row = page.entries.find((entry) => entry.cursor === task.id);
            if (
              row !== undefined &&
              row.kind !== "rollbackBoundary" &&
              row.type === USER_MESSAGE_EVENT_TYPE
            ) {
              link = cloudTaskLinkOf(row.payload);
            }
          }
          if (link === undefined) {
            throw new RefusalError(
              refuse("cloud-attempt-diff", "task-missing", "Cloud task not found"),
            );
          }
          const reply = unwrapDaemonReply(
            await callDaemon(
              bridge,
              "cloud.task.diff.read",
              {
                taskId: link.taskId,
                attempt: task.attempt,
              },
              { signal },
            ),
          );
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
