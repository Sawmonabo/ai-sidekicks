// What the approval card and the inspector's Rules section call each approval value on screen.
// Each table is keyed by the contract's type, so a value the contract adds does not compile
// until it has words.

import type {
  ApprovalCategory,
  ApprovalProjectionRow,
  ApprovalState,
  RememberedRule,
  RememberedRuleSense,
  RememberedScopeKind,
} from "@ai-sidekicks/contracts/approval";
import type { ToolCallActionKind } from "@ai-sidekicks/contracts/provider/tool-call";

import { toolDisplayName } from "./tool-labels.js";

/** The same tool word and server on the card, its answers and the remembered rule.
 * Only labels use these words. Answers keep the exact subject the daemon supplied.
 */
export function approvalSubject(record: ApprovalProjectionRow | RememberedRule): string {
  const target = "subject" in record ? record.action : record;
  if (target?.toolServer === undefined)
    return "subject" in record ? record.subject : record.scope.pattern;
  return toolDisplayName({
    word: target.toolWord ?? "Tool",
    server: target.toolServer.serverName,
    family: undefined,
  });
}

/** When a pending level or revocation will take effect. */
export const WAITING_CHANGE_LINE = "Applies when background work ends";

/** The palette category the approval rows and the rule revocations sit under. */
export const APPROVAL_COMMAND_GROUP = "Approvals";

/** What a category is called on screen, in words; the wire token is rendered beside it, in mono. */
export const APPROVAL_CATEGORY_LABELS: Readonly<Record<ApprovalCategory, string>> = {
  toolExecution: "Run a tool",
  fileWrite: "Write to a file",
  networkAccess: "Reach the network",
  destructiveGit: "Change git history",
  gate: "Pass a gate",
};

/** The act an ask names, the noun that opens the card's summary line. */
export const APPROVAL_ACTION_NOUNS: Readonly<Record<ToolCallActionKind, string>> = {
  command: "Shell command",
  commandInput: "Terminal input",
  fileChange: "File change",
  fileRead: "File read",
  search: "Search",
  network: "Network request",
  tool: "Tool call",
};

/** The label over the fixed-width block of what is asked about, for the kinds that carry one. */
export const APPROVAL_ACTION_BLOCK_LABELS: Readonly<Partial<Record<ToolCallActionKind, string>>> = {
  command: "Command",
  commandInput: "Terminal input",
};

/** What a state is called on screen. */
export const APPROVAL_STATE_LABELS: Readonly<Record<ApprovalState, string>> = {
  pending: "Waiting on a decision",
  approved: "Approved",
  rejected: "Rejected",
  canceled: "Canceled",
};

/** A remembered rule's reach, in the words the card's answers and its Rules row use. */
export const RULE_SCOPE_LABELS: Readonly<Record<RememberedScopeKind, string>> = {
  session: "this session",
  project: "this project",
};

/** What a remembered rule does to its subject, as its Rules row reads. */
export const RULE_SENSE_LABELS: Readonly<Record<RememberedRuleSense, string>> = {
  allow: "Allow",
  block: "Block",
};
