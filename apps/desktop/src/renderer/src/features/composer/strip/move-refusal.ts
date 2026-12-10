// The line a worktree move that did not happen draws on its tree's row: a pick the service refused,
// or a pending move it dropped because the tree was removed while the move waited. A removed tree
// and the refusal that names what stands in the way take words of their own, filled with the
// tree's name or the path sent; any other refusal reads `Couldn't move` with its code's words as
// its cause, never the service's sentence, which can name an id. The line carries the app's own
// code, so it is drawn as worded.

import type { RefusalCode } from "@ai-sidekicks/contracts/jsonrpc/refusal";
import type { RepoMountOutsideTrustEnvelopeReason } from "@ai-sidekicks/contracts/repo/folders";

import { refusalCause } from "#renderer/lib/code-words.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";

/** The tree a move sent the session to: its folder, and the name its row reads. */
export interface MovedTree {
  readonly path: string;
  readonly name: string;
}

/**
 * Why a move did not happen: the service refused the pick, or it dropped the pending move because
 * the tree it went to was removed.
 */
export type MoveFailure =
  | { readonly kind: "refused"; readonly refusal: ExtendedRefusal }
  | { readonly kind: "treeRemoved" };

/** The line a move to `tree` that did not happen is said in, in place on the tree's row. */
export function moveRefusalLine(
  failure: MoveFailure,
  tree: MovedTree,
): Pick<Refusal, "code" | "detail"> {
  return { code: MOVE_REFUSED_CODE, detail: moveRefusalWords(failure, tree) };
}

/** The code of a move line, which the app words. */
const MOVE_REFUSED_CODE = "worktree-move-refused";

function moveRefusalWords(failure: MoveFailure, tree: MovedTree): string {
  if (
    failure.kind === "treeRemoved" ||
    outsideTrustEnvelopeReason(failure.refusal) ===
      ("worktreeRemoved" satisfies RepoMountOutsideTrustEnvelopeReason)
  ) {
    return `Couldn't move · ${tree.name} was removed`;
  }
  const { refusal } = failure;
  if (
    outsideTrustEnvelopeReason(refusal) ===
    ("outsideProject" satisfies RepoMountOutsideTrustEnvelopeReason)
  ) {
    return `Couldn't move · ${tree.path} is not a worktree of this project`;
  }
  return `Couldn't move · ${refusalCause(refusal.code, refusal.reason, refusal.detail)}`;
}

/** The reason a refusal for a folder outside the project's trees gives, else `undefined`. */
function outsideTrustEnvelopeReason(refusal: ExtendedRefusal): string | undefined {
  return refusal.code === ("repoMount.outsideTrustEnvelope" satisfies RefusalCode)
    ? refusal.reason
    : undefined;
}
