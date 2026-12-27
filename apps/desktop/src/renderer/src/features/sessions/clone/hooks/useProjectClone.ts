import { useEffect, useLayoutEffect, useState } from "react";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type {
  CloneQuestionId,
  ProjectCloneFolderReadResponse,
  ProjectCloneStatus,
} from "@ai-sidekicks/contracts/repo/clone";

import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useSubjectScopedResource } from "#renderer/hooks/subject-scoped/useSubjectScopedResource.js";
import { CONTROLLER_DISPOSAL } from "#renderer/lib/subject-scoped/disposal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { GenerationLatch } from "#renderer/lib/reads/generation-latch.js";
import { TRANSIENT_STATUS_DURATION_MS } from "#renderer/lib/transient-status.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { usePushDrivenRead } from "#renderer/store/reads/hooks/usePushDrivenRead.js";
import {
  rereadProjectClone,
  watchProjectClone,
  type CloneReading,
} from "#renderer/services/daemon/clone.js";
import {
  callDaemon,
  type DaemonReply,
  unwrapDaemonReply,
} from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { cancelClone } from "../submit.js";

/** Follow the clone independently of a send. Only a completion seen live says "Cloned". */
export function useProjectClone(bridge: PlatformBridge, projectId: ProjectId): CloneProgress {
  const clock = useClock();
  const { value, publish } = useSubjectScopedState<CloneReading | undefined | null>(
    bridge,
    projectId,
    () => undefined,
  );
  const status = value?.status === "served" ? value.value : undefined;
  const isDone = status?.state === "done";
  const isWatching = value !== null && !isDone;
  useEffect(() => {
    if (isWatching) {
      return watchProjectClone(bridge, projectId, (next) => {
        publish((previous) =>
          next.status === "served" && next.value.state === "done" && previous?.status !== "served"
            ? null
            : next,
        );
      });
    }
    return undefined;
  }, [bridge, projectId, publish, isWatching]);
  useEffect(() => {
    if (!isDone) {
      return;
    }
    const timer = clock.scheduleTimeout(() => {
      publish(null);
    }, TRANSIENT_STATUS_DURATION_MS);
    return () => {
      clock.cancel(timer);
    };
  }, [clock, isDone, publish]);

  const folderKey = status?.state === "cloning" ? projectId : undefined;
  const { value: folderRead } = useSubjectScopedResource<
    PushDrivenRead<ProjectCloneFolderReadResponse> | undefined
  >(
    bridge,
    folderKey,
    () =>
      folderKey === undefined
        ? undefined
        : new PushDrivenRead<ProjectCloneFolderReadResponse>({
            origin: "project.clone.folder.read",
            clock,
            shouldRetryFailedReads: true,
            read: async (signal) =>
              unwrapDaemonReply(
                await callDaemon(bridge, "project.clone.folder.read", { projectId }, { signal }),
              ),
            subscribe: () => () => undefined,
          }),
    CONTROLLER_DISPOSAL,
  );
  useEffect(() => {
    folderRead?.start();
  }, [folderRead]);
  const folder = usePushDrivenRead(folderRead);

  const [flight] = useState(() => new GenerationLatch());
  const { value: action, publish: setAction } = useSubjectScopedState<{
    readonly isBusy: boolean;
    readonly failure?: string;
  }>(bridge, projectId, () => ({ isBusy: false }));
  useLayoutEffect(() => () => flight.supersedeAll(), [bridge, projectId, flight]);

  async function act(request: () => Promise<DaemonReply<unknown>>, action: string): Promise<void> {
    const claim = flight.claim(bridge, projectId);
    if (claim === undefined) {
      return;
    }
    setAction({ isBusy: true });
    try {
      const reply = await request();
      claim.settle(() => {
        if (reply.status === "served") {
          setAction({ isBusy: false });
          return;
        }
        setAction({
          isBusy: false,
          failure: refusedActWords(action, reply.refusal),
        });
      });
    } finally {
      claim.release();
    }
  }

  const streamFailed = value?.status === "refused";
  const folderFailed = folder.kind === "failed";
  return {
    status,
    repository: folder.kind === "loaded" ? folder.value.repository : undefined,
    failure: streamFailed
      ? "Couldn't check the clone"
      : folderFailed
        ? "Couldn't read the repository name"
        : action.failure,
    readAgain:
      streamFailed && value.retryStanding === "spent"
        ? () => {
            rereadProjectClone(bridge, projectId);
          }
        : folderFailed && folder.retryStanding === "spent"
          ? () => {
              folderRead?.refresh("user-request");
            }
          : undefined,
    isBusy: action.isBusy,
    cancel: () => {
      if (status?.state === "cloning") {
        const { clientIdempotencyKey } = status;
        void act(() => cancelClone(bridge, { kind: "start", clientIdempotencyKey }), "cancel");
      } else if (status?.state === "pullingLargeFiles") {
        const { pullId } = status;
        void act(() => cancelClone(bridge, { kind: "largeFiles", projectId, pullId }), "cancel");
      }
    },
    pull: () => {
      void act(
        () => callDaemon(bridge, "project.largeFile.pull", { projectId }),
        "get large files",
      );
    },
    answer: (questionId, answer) => {
      void act(
        () => callDaemon(bridge, "project.clone.answer", { projectId, questionId, answer }),
        "answer",
      );
    },
  };
}

interface CloneProgress {
  readonly status: ProjectCloneStatus | undefined;
  readonly repository: string | undefined;
  readonly failure: string | undefined;
  readonly readAgain: (() => void) | undefined;
  readonly isBusy: boolean;
  readonly cancel: () => void;
  readonly pull: () => void;
  readonly answer: (questionId: CloneQuestionId, answer: string) => void;
}
