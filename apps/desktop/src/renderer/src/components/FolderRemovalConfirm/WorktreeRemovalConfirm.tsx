import type { ReactNode } from "react";
import type { WorktreeRemovalRisks } from "@ai-sidekicks/contracts/worktree/lifecycle";

import { removalRisks } from "#renderer/lib/worktree-removal.js";
import { FolderRemovalConfirm } from "./FolderRemovalConfirm.js";

/** Only the explicit discard action grants consent to move the entire tree aside. */
export function WorktreeRemovalConfirm(props: {
  readonly risks: WorktreeRemovalRisks;
  readonly pending: boolean;
  readonly onCancel: () => void;
  readonly onConfirm: (discard: boolean) => void;
}): ReactNode {
  const risks = removalRisks(props.risks);
  return (
    <FolderRemovalConfirm
      label={risks === undefined ? "Remove" : "Discard and remove"}
      pending={props.pending}
      onCancel={props.onCancel}
      onConfirm={() => props.onConfirm(risks !== undefined)}
    >
      {risks === undefined ? "Clean and unused" : `${risks} · A copy is kept until you delete it`}
    </FolderRemovalConfirm>
  );
}
