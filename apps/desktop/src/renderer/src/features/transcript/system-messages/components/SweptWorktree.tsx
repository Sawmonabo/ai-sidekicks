import { useState, type ReactNode } from "react";

import type { WorktreeId } from "@ai-sidekicks/contracts/worktree/lifecycle";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { usePutBackWorktree } from "#renderer/services/daemon/hooks/usePutBackWorktree.js";
import { useRemovedWorktrees } from "#renderer/services/daemon/hooks/useRemovedWorktrees.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** A sweep is permanent history. Its action lasts only as long as the original tree's copy. */
export function SweptWorktree({ worktreeId }: { readonly worktreeId: WorktreeId }): ReactNode {
  const bridge = usePlatformBridge();
  const { state, refresh } = useRemovedWorktrees(bridge);
  const putBack = usePutBackWorktree(bridge);
  const [receipt, setReceipt] = useState<string>();
  if (state.kind === "failed") {
    return (
      <InlineRefusal
        isQuiet
        code={state.refusal.code}
        detail="Couldn't load kept worktrees"
        onTryAgain={state.retryStanding === "spent" ? refresh : undefined}
      />
    );
  }
  const copy =
    state.kind === "loaded"
      ? state.value.find((entry) => entry.originalWorktreeId === worktreeId)
      : undefined;
  return (
    <>
      {copy === undefined ? null : (
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={putBack.pending}
          onClick={() => putBack.restore(copy, setReceipt)}
        >
          Put back
        </button>
      )}
      {putBack.failure === undefined ? null : (
        <InlineRefusal code="worktree-restore-refused" detail={putBack.failure} />
      )}
      {receipt === undefined ? null : (
        <AnnouncedLine element="span" words={receipt} politeness="polite" />
      )}
    </>
  );
}
