import { CONNECTION_UNAVAILABLE_CODE } from "@ai-sidekicks/contracts/jsonrpc/message";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import {
  PROJECT_CLONE_REFUSED_CODE,
  type ProjectCloneCancelRequest,
  type ProjectCloneFolderReadResponse,
} from "@ai-sidekicks/contracts/repo/clone";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { lastPathSegment } from "#renderer/lib/path-segment.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { SessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { projectLists } from "#renderer/store/projects/list.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** One Clone press. Losing the form withdraws focus only, while Cancel withdraws the work. */
export interface CloneSubmission {
  readonly bridge: PlatformBridge;
  readonly frameStore: WindowStore;
  readonly projectId?: ProjectId;
  readonly url: string;
  /** A single memoized read for this exact URL, parent and retry project. */
  readonly preview: Promise<DaemonReply<ProjectCloneFolderReadResponse>>;
  readonly isCurrent: () => boolean;
  readonly onCloned: SessionDestinations["openClone"];
}

/** Keep the key of an unanswered Clone until its answer or cancellation is known. */
export class UnsettledClone {
  #pending: PendingClone | undefined;
  #isCanceled = false;

  /** Stop even a start still waiting for its project id. A late answer cannot open a session. */
  public cancel(): void {
    this.#isCanceled = true;
    const pending = this.#pending;
    if (pending !== undefined) {
      this.#pending = undefined;
      void withdraw(pending).then((failure) => {
        if (failure !== undefined) {
          reportAway(pending.frameStore, failure);
        }
      });
    }
  }

  /** Navigation leaves an explicit start running, but closes a failed form's unanswered retry. */
  public leave(): void {
    if (this.#pending?.isUnanswered) {
      this.cancel();
    }
  }

  /** Replaying the same form recovers its project. Changing it first withdraws any lost start. */
  public async submit(submission: CloneSubmission): Promise<string | undefined> {
    const { bridge, frameStore, projectId, url, isCurrent } = submission;
    const route = frameStore.getState().routeWriteCount;
    const preview = await submission.preview;
    if (this.#isCanceled) {
      return undefined;
    }
    const parentFolder =
      preview.status === "served" ? preview.fileRefs?.[preview.value.folder] : undefined;
    if (preview.status === "refused" || parentFolder === undefined) {
      return reportFailure("Couldn't read the clone folder");
    }
    const { destination, place } = preview.value;
    const previous = this.#pending;
    if (previous !== undefined && previous.preview !== submission.preview) {
      const failure = await withdraw(previous);
      if (this.#isCanceled) {
        return undefined;
      }
      if (failure !== undefined) {
        return reportFailure(failure);
      }
      this.#pending = undefined;
    }
    const pending: PendingClone = (this.#pending ??= {
      bridge,
      frameStore,
      preview: submission.preview,
      clientIdempotencyKey: crypto.randomUUID(),
      isUnanswered: false,
    });
    pending.isUnanswered = false;
    const request = {
      url,
      clientIdempotencyKey: pending.clientIdempotencyKey,
      parentFolder,
      ...(place === undefined ? {} : { place }),
      ...(projectId === undefined ? {} : { projectId }),
    };
    let reply = await callDaemon(bridge, "project.clone.start", request);
    if (
      !this.#isCanceled &&
      answerLost(reply) &&
      bridge.transportReconnect.reachability !== "unreachable"
    ) {
      reply = await callDaemon(bridge, "project.clone.start", request);
    }
    if (this.#isCanceled) {
      return undefined;
    }
    if (reply.status === "refused") {
      if (answerLost(reply)) {
        pending.isUnanswered = true;
        if (!isCurrent()) {
          this.cancel();
        }
      } else {
        this.#pending = undefined;
      }
      return reportFailure(startFailure(reply.refusal, destination));
    }

    this.#pending = undefined;
    const started = reply.value.projectId;
    if (started !== projectId) {
      const focus = isCurrent() && frameStore.getState().routeWriteCount === route;
      const projects = projectLists.stateOf(projectListFeedFor(bridge));
      const listed =
        projects.status === "served"
          ? projects.projects.find((entry) => entry.projectId === started)
          : undefined;
      // Use the service's preview, never the submitted address, which may include credentials.
      const name = listed?.name ?? lastPathSegment(destination ?? preview.value.repository ?? "");
      submission.onCloned({ projectId: started, name }, focus);
    }
    return undefined;

    function reportFailure(detail: string): string {
      if (!isCurrent()) {
        reportAway(frameStore, detail);
      }
      return detail;
    }
  }
}

/** A withdrawal is idempotent. Retry a lost answer once, on reconnection if the link is down. */
export async function cancelClone(
  bridge: PlatformBridge,
  target: ProjectCloneCancelRequest,
): Promise<DaemonReply<unknown>> {
  const reply = await callDaemon(bridge, "project.clone.cancel", target);
  if (!answerLost(reply)) {
    return reply;
  }
  const signal = bridge.transportReconnect;
  if (signal.reachability === "unreachable") {
    await new Promise<void>((resolve) => {
      const stop = signal.subscribe(() => {
        stop();
        resolve();
      });
    });
  }
  return callDaemon(bridge, "project.clone.cancel", target);
}

interface PendingClone {
  readonly bridge: PlatformBridge;
  readonly frameStore: WindowStore;
  readonly preview: CloneSubmission["preview"];
  readonly clientIdempotencyKey: string;
  isUnanswered: boolean;
}

async function withdraw(pending: PendingClone): Promise<string | undefined> {
  const canceled = await cancelClone(pending.bridge, {
    kind: "start",
    clientIdempotencyKey: pending.clientIdempotencyKey,
  });
  return canceled.status === "refused" ? refusedActWords("cancel", canceled.refusal) : undefined;
}

function answerLost(reply: DaemonReply<unknown>): boolean {
  return (
    reply.status === "refused" &&
    (reply.refusal.code === CONNECTION_UNAVAILABLE_CODE ||
      reply.refusal.code === "call-rejected" ||
      reply.refusal.code === "reply-unreadable")
  );
}

function reportAway(frameStore: WindowStore, detail: string): void {
  frameStore.raiseBanner({
    id: crypto.randomUUID(),
    dismissible: true,
    code: "clone-refused",
    detail,
  });
}

function startFailure(refusal: ExtendedRefusal, destination: string | undefined): string {
  if (
    destination !== undefined &&
    refusal.code === PROJECT_CLONE_REFUSED_CODE &&
    refusal.reason === "destinationNotEmpty"
  ) {
    return `${destination} is already there and is not empty.`;
  }
  return refusal.cause === undefined
    ? refusedActWords("clone", refusal)
    : `Couldn't clone · ${refusal.cause}`;
}
