import type { RemovedWorktreeId } from "@ai-sidekicks/contracts/worktree/lifecycle";
import type { WorktreeRestoreRefusal } from "@ai-sidekicks/contracts/worktree/removed";

import { refusedActWords } from "#renderer/lib/code-words.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { callDaemon } from "../reply.js";
import { removedWorktreesFor } from "./removed.js";

/** Put a kept tree back without moving any sessions. Say when Git needed another branch. */
export async function putBackWorktree(
  bridge: PlatformBridge,
  removedWorktreeId: RemovedWorktreeId,
  branch: string,
): Promise<
  | { readonly restored: true; readonly receipt: string | undefined }
  | { readonly restored: false; readonly failure: string }
> {
  const reply = await callDaemon(bridge, "worktree.restore", { removedWorktreeId });
  if (reply.status === "refused") {
    return { restored: false, failure: refusedActWords("put back", reply.refusal) };
  }
  if (reply.value.outcome === "refused") {
    return { restored: false, failure: putBackRefusal(reply.value.refusal) };
  }
  removedWorktreesFor(bridge).refresh();
  return {
    restored: true,
    receipt: reply.value.onNewBranch
      ? `Put back on ${reply.value.branch} · ${branch} has moved since`
      : undefined,
  };
}

function putBackRefusal(refusal: WorktreeRestoreRefusal): string {
  switch (refusal.reason) {
    case "projectNotAttached":
      return "Couldn't put back · The project is no longer attached";
    case "repositoryMissing":
      return `Couldn't put back · The repository is no longer at ${refusal.path}`;
    case "keptTreeMissing":
      return "Couldn't put back · The kept copy's files are gone";
  }
}
