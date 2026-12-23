import { useState } from "react";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { ProjectBranchListResponse } from "@ai-sidekicks/contracts/repo/git-reads";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { callDaemon, type DaemonReply } from "../reply.js";

/** Both base pickers use the project's order and the same retry without losing the selected base. */
export function useBranchList(
  bridge: PlatformBridge,
  repoMountId: RepoMountId | undefined,
): {
  readonly listing: ProjectBranchListResponse | undefined;
  readonly retry: (() => void) | undefined;
} {
  const [revision, refresh] = useState(0);
  type Reply = DaemonReply<ProjectBranchListResponse>;
  const { value } = useSubjectRead<Reply, Reply | undefined>(
    bridge,
    repoMountId,
    (_key, signal) =>
      repoMountId === undefined
        ? undefined
        : callDaemon(bridge, "project.branch.list", { repoMountId }, { signal }),
    { unsettled: () => undefined, settled: (reply) => reply },
    revision,
  );
  return {
    listing: value?.status === "served" ? value.value : undefined,
    retry: value?.status === "refused" ? () => refresh((current) => current + 1) : undefined,
  };
}
