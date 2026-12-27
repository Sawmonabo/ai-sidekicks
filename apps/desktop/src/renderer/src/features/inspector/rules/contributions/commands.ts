import type { RememberedRule, RememberedRuleId } from "@ai-sidekicks/contracts/approval";
import {
  approvalSubject,
  RULE_SCOPE_LABELS,
  RULE_SENSE_LABELS,
} from "#renderer/lib/approval-vocabulary.js";

/** The palette and the list both act on the rules still in force. */
export interface RevokeRuleCommandInput {
  readonly rules: readonly RememberedRule[];
  readonly onRevoke: (ruleId: RememberedRuleId, source: "row" | "palette") => void;
}

/** The row and command name each rule by the effect and reach a person can recognize. */
export function ruleLabel(rule: RememberedRule): string {
  const { scope } = rule;
  return (
    RULE_SENSE_LABELS[scope.sense] +
    " " +
    approvalSubject(rule) +
    " · " +
    RULE_SCOPE_LABELS[scope.kind]
  );
}
