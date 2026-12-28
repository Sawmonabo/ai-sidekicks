import { useMemo, useState } from "react";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { ProjectBranchListResponse } from "@ai-sidekicks/contracts/repo/git-reads";
import type { RestoredReview } from "#renderer/store/window/store.js";
import type { ReviewChange } from "../session/hooks/useBranchContext.js";
import { useDaemonRead } from "./useDaemonRead.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { useClockLocale } from "../../platform/hooks/useClockLocale.js";
import { callDaemon } from "../reply.js";

/** Both base pickers use the project's order and the same retry without losing the selected base. */
export function useBranchList(
  bridge: PlatformBridge,
  repoMountId: RepoMountId | undefined,
  takeBranches?: RestoredReview["takeBranches"],
  change?: ReviewChange,
): {
  readonly refresh: () => void;
  readonly listing: ProjectBranchListResponse | undefined;
  readonly locale: string;
  readonly failed: boolean;
  readonly retry: (() => void) | undefined;
} {
  const [revision, setRevision] = useState(0);
  const locale = useClockLocale();
  const refresh = (): void => setRevision((current) => current + 1);
  const current = useMemo(() => ({ revision, change }), [revision, change]);
  const { reply, retry } = useDaemonRead<ProjectBranchListResponse>(
    repoMountId === undefined
      ? undefined
      : (signal) => {
          const saved =
            revision === 0
              ? takeBranches?.(bridge.transportReconnect.connection, repoMountId)
              : undefined;
          if (saved) return Promise.resolve({ status: "served" as const, value: saved });
          return callDaemon(bridge, "project.branch.list", { repoMountId }, { signal });
        },
    current,
    repoMountId === undefined ? undefined : { subject: bridge, key: repoMountId },
  );
  return {
    refresh,
    locale,
    listing: reply?.status === "served" ? reply.value : undefined,
    failed: reply?.status === "refused",
    retry,
  };
}
