import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type { ProjectCloneStatus } from "@ai-sidekicks/contracts/repo/clone";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionRecord } from "@ai-sidekicks/contracts/session/methods";

import type { Unsubscribe } from "#shared/preload-api.js";
import { settleUnlessAbandoned } from "#renderer/lib/reads/scope.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import { watchProjectClone } from "#renderer/services/daemon/clone.js";
import {
  abandonedReadRefusal,
  callDaemon,
  type DaemonReply,
} from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/**
 * A project still cloning keeps a new session provisioning until attachment. The clone stream
 * restates the outcome on open, including a cancellation that never changes the session list.
 */
export async function readAfterClone(
  bridge: PlatformBridge,
  projectId: ProjectId,
  sessionId: SessionId,
  signal: AbortSignal,
): Promise<DaemonReply<SessionRecord>> {
  const outcome = await waitForClone(bridge, projectId, signal);
  if (outcome.status === "refused") {
    return outcome;
  }
  const clone = outcome.value;
  if (clone.state === "failed" && clone.step === "clone") {
    return { status: "refused", refusal: refuse("sessions", "clone-failed", "Clone failed") };
  }
  // Attachment finishes every waiting session before publishing its outcome. A failure at
  // the sessions step can belong to a different session, so read this one's committed state.
  const read = await callDaemon(bridge, "session.read", { sessionId }, { signal });
  if (read.status === "refused") {
    return read;
  }
  // Canceling a later large-file pull emits the same status as canceling the clone. An
  // already attached session is still usable after the pull stops.
  if (clone.state === "canceled" && read.value.session.state === "provisioning") {
    return { status: "refused", refusal: refuse("sessions", "clone-canceled", "Clone canceled") };
  }
  return { status: "served", value: read.value.session };
}

async function waitForClone(
  bridge: PlatformBridge,
  projectId: ProjectId,
  signal: AbortSignal,
): Promise<DaemonReply<ProjectCloneStatus>> {
  let stop: Unsubscribe | undefined;
  const pending = new Promise<DaemonReply<ProjectCloneStatus>>((resolve) => {
    stop = watchProjectClone(bridge, projectId, (reading) => {
      if (reading.status === "refused" || reading.value.state !== "cloning") {
        resolve(reading);
      }
    });
  });
  try {
    const result = await settleUnlessAbandoned(pending, signal);
    return result.status === "abandoned"
      ? { status: "refused", refusal: abandonedReadRefusal() }
      : result.value;
  } finally {
    stop?.();
  }
}
