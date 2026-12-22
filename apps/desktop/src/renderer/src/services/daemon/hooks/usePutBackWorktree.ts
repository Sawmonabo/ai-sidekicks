import { useState } from "react";
import type { RemovedWorktree } from "@ai-sidekicks/contracts/worktree/removed";
import type { PlatformBridge } from "../../platform/bridge.js";
import { putBackWorktree } from "../worktree/restore.js";

/** Restore from a kept copy without moving a swept session back to its old folder. */
export function usePutBackWorktree(bridge: PlatformBridge): {
  readonly pending: boolean;
  readonly failure: string | undefined;
  readonly restore: (tree: RemovedWorktree, onRestored: (receipt?: string) => void) => void;
} {
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState<string>();
  return {
    pending,
    failure,
    restore: (tree, onRestored) => {
      setPending(true);
      setFailure(undefined);
      void putBackWorktree(bridge, tree.removedWorktreeId, tree.branch).then((reply) => {
        setPending(false);
        if (reply.restored) onRestored(reply.receipt);
        else setFailure(reply.failure);
      });
    },
  };
}
