// The approval card's summary line: the act the ask names, then where it acts, then who asked when
// that is not the session's own agent, as `Shell command in the fix-auth worktree, asked by
// a11y-audit`. A session with no worktree drops the place.

import type { ApprovalAction } from "@ai-sidekicks/contracts/approval";

import { APPROVAL_ACTION_NOUNS } from "#renderer/lib/approval-vocabulary.js";

/**
 * Where an ask acts: the session's worktree, named as the message box's strip names it, or a
 * chat's workspace.
 */
export type ApprovalPlace =
  | { readonly kind: "worktree"; readonly name: string }
  | { readonly kind: "chatWorkspace" };

/** The summary line for `action`, in `place` when there is one, naming `askedBy` when given. */
export function approvalSummaryLine(
  action: ApprovalAction | undefined,
  place: ApprovalPlace | undefined,
  askedBy: string | undefined,
): string {
  const where =
    place === undefined || (action === undefined && place.kind === "chatWorkspace")
      ? ""
      : ` ${placeWords(place)}`;
  const who = askedBy === undefined ? "" : `, asked by ${askedBy}`;
  const noun = action === undefined ? "Workflow gate" : APPROVAL_ACTION_NOUNS[action.kind];
  return `${noun}${where}${who}`;
}

function placeWords(place: ApprovalPlace): string {
  return place.kind === "worktree" ? `in the ${place.name} worktree` : "in this chat's workspace";
}
