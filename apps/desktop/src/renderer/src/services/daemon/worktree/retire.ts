import type { RemovedWorktreeId, WorktreeId } from "@ai-sidekicks/contracts/worktree/lifecycle";

import { refusedActWords } from "#renderer/lib/code-words.js";
import { busyFolderWords } from "#renderer/lib/worktree-removal.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { callDaemon } from "../reply.js";
import { removedWorktreesFor } from "./removed.js";

/** A stale clean removal can only ask for a fresh read. It never retries as a discard. */
export async function retireWorktree(
  bridge: PlatformBridge,
  worktreeId: WorktreeId,
  name: string,
  discard: boolean,
  sessionNameOf: (sessionId: string) => string | undefined,
): Promise<
  | { readonly outcome: "removed"; readonly kept: RemovedWorktreeId | undefined }
  | { readonly outcome: "changed" }
  | { readonly outcome: "busy" | "refused"; readonly code: string; readonly detail: string }
> {
  const reply = await callDaemon(bridge, "worktree.retire", { worktreeId, discard });
  if (reply.status === "served") {
    const kept = reply.value.kept?.removedWorktreeId;
    if (kept !== undefined) removedWorktreesFor(bridge).refresh();
    return { outcome: "removed", kept };
  }
  if (reply.refusal.reason === "hasChanges") return { outcome: "changed" };
  if (reply.refusal.reason === "rootBusy") {
    const sessionId = reply.refusal.holder?.sessionId;
    return {
      outcome: "busy",
      code: "worktree-busy",
      detail: busyFolderWords(sessionId === undefined ? undefined : sessionNameOf(sessionId)),
    };
  }
  return {
    outcome: "refused",
    code: "worktree-remove-refused",
    detail: refusedActWords(`remove ${name}`, reply.refusal),
  };
}
