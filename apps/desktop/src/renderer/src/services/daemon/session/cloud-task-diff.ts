import type { EventCursor, SessionId } from "@ai-sidekicks/contracts/session/id";
import type { CloudTaskDiffReadResponse } from "@ai-sidekicks/contracts/cloud";
import { USER_MESSAGE_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/operations";
import type { CloudTaskComparisonRef } from "#renderer/routing/panes/address.js";
import { cloudTaskLinkOf } from "#renderer/store/session/events/wire-payload.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { callDaemon, type DaemonReply } from "../reply.js";
import { heldIdAsWireId } from "../wire/identifiers.js";

/** An attempt can outlive the transcript window. Only read the row at its saved cursor. */
export async function readCloudTaskDiff(
  bridge: PlatformBridge,
  source: SessionStore | string,
  task: CloudTaskComparisonRef,
  signal: AbortSignal,
): Promise<DaemonReply<CloudTaskDiffReadResponse> | undefined> {
  const sessionId = typeof source === "string" ? source : source.sessionId;
  const held =
    typeof source === "string"
      ? undefined
      : source.snapshot().transcript.find((event) => event.cursor === task.id);
  let link =
    held?.kind === USER_MESSAGE_EVENT_TYPE && held.payload !== undefined
      ? cloudTaskLinkOf(held.payload)
      : undefined;
  if (!held) {
    const page = await callDaemon(
      bridge,
      "transcript.read",
      {
        sessionId: heldIdAsWireId<SessionId>(sessionId),
        aroundCursor: heldIdAsWireId<EventCursor>(task.id),
        limit: 1,
      },
      { signal },
    );
    if (page.status === "refused") return page;
    const row = page.value.entries.find((entry) => entry.cursor === task.id);
    if (row && row.kind !== "rollbackBoundary" && row.type === USER_MESSAGE_EVENT_TYPE)
      link = cloudTaskLinkOf(row.payload);
  }
  if (!link || !("taskId" in link)) return undefined;
  return callDaemon(
    bridge,
    "cloud.task.diff.read",
    { taskId: link.taskId, attempt: task.attempt },
    { signal },
  );
}
