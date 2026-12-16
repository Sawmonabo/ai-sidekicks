import { useEffect, useLayoutEffect, useState } from "react";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type {
  CloneQuestionId,
  ProjectCloneFolderReadResponse,
  ProjectCloneStatus,
} from "@ai-sidekicks/contracts/repo/clone";

import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { GenerationLatch } from "#renderer/lib/reads/generation-latch.js";
import { TRANSIENT_STATUS_DURATION_MS } from "#renderer/lib/transient-status.js";
import { rereadProjectClone, watchProjectClone } from "#renderer/services/daemon/clone.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { cancelClone } from "../submit.js";

/** Follow the clone independently of a send. Only a completion seen live says "Cloned". */
export function useProjectClone(bridge: PlatformBridge, projectId: ProjectId): CloneProgress {
  const clock = useClock();
  const { value, publish } = useSubjectScopedState<Reading | undefined | null>(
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

  const [revision, setRevision] = useState(0);
  const { value: folder } = useSubjectRead<FolderReply, FolderReply | undefined>(
    bridge,
    status?.state === "cloning" ? projectId : undefined,
    (key, signal) =>
      key === undefined
        ? undefined
        : callDaemon(bridge, "project.clone.folder.read", { projectId }, { signal }),
    { unsettled: () => undefined, settled: (reply) => reply },
    revision,
  );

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
  const folderFailed = folder?.status === "refused";
  return {
    status,
    repository: folder?.status === "served" ? folder.value.repository : undefined,
    failure: streamFailed
      ? "Couldn't check the clone"
      : folderFailed
        ? "Couldn't read the repository name"
        : action.failure,
    readAgain: streamFailed
      ? () => {
          rereadProjectClone(bridge, projectId);
        }
      : folderFailed
        ? () => {
            setRevision((count) => count + 1);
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
type Reading = DaemonReply<ProjectCloneStatus>;

type FolderReply = DaemonReply<ProjectCloneFolderReadResponse>;
