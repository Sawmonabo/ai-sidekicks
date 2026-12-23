import { useEffect, useState } from "react";

import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { RefreshScheduler } from "#renderer/lib/reads/refresh/scheduler.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";

/** Debounce typing and accept a Git check only for the complete name that was checked. */
export function useWorktreeName(
  bridge: PlatformBridge,
  repoMountId: RepoMountId,
  name: string | undefined,
): {
  readonly accepted: boolean;
  readonly error: string | undefined;
  readonly retry: (() => void) | undefined;
} {
  const clock = useClock();
  const [revision, refresh] = useState(0);
  type Answer = { readonly refused: boolean; readonly error: string | undefined };
  const { value: checked, publish } = useSubjectScopedState<Answer | undefined>(
    bridge,
    JSON.stringify([repoMountId, name, revision]),
    () => undefined,
  );
  useEffect(() => {
    if (name === undefined) return;
    const reads = new RefreshScheduler({
      clock,
      perform: async (_reasons, round) => {
        const reply = await callDaemon(
          bridge,
          "project.branch.check",
          { repoMountId, branchName: name },
          { signal: round.signal },
        );
        round.settle(() => {
          publish({
            refused: reply.status === "refused",
            error:
              reply.status === "served" ? reply.value.refusal : "Couldn't check the branch name",
          });
        });
      },
    });
    reads.request("user-request");
    return () => reads.dispose();
  }, [bridge, repoMountId, name, clock, publish]);
  return {
    accepted: checked !== undefined && checked.error === undefined,
    error: name === undefined ? "Enter a name first" : checked?.error,
    retry: checked?.refused ? () => refresh((current) => current + 1) : undefined,
  };
}
