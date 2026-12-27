import type { RememberedRuleId, RememberedScope } from "@ai-sidekicks/contracts/approval";
import type { SessionWaitingChange } from "@ai-sidekicks/contracts/session/controls/events";
import { compareInstants, parseInstant } from "#renderer/lib/instant.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import {
  approvalSubject,
  RULE_SCOPE_LABELS,
  RULE_SENSE_LABELS,
  WAITING_CHANGE_LINE,
} from "#renderer/lib/approval-vocabulary.js";
import { ruleLabel, type RevokeRuleCommandInput } from "../contributions/commands.js";
import { useRevokeRuleCommands } from "../hooks/useRevokeRuleCommands.js";

import "./RememberedRules.css";

/** A revoke can still be waiting for the provider after it has left the editable rules. */
export function RememberedRules(
  props: RevokeRuleCommandInput & {
    readonly waiting?: readonly SessionWaitingChange[] | undefined;
    readonly failures?: ReadonlyMap<RememberedRuleId, Refusal>;
  },
): React.JSX.Element {
  const revoked = props.waiting?.filter((change) => change.kind === "ruleRevoked");
  // Another window's revoke may reach this window before the updated list does.
  const rules = revoked?.length
    ? props.rules.filter(
        (rule) =>
          !revoked.some(({ category, scope, since }) => {
            if (
              rule.category !== category ||
              rule.scope.kind !== scope.kind ||
              rule.scope.sense !== scope.sense ||
              rule.scope.pattern !== scope.pattern
            )
              return false;
            const order = compareInstants(parseInstant(rule.grantedAt), parseInstant(since));
            return order <= 0;
          }),
      )
    : props.rules;
  useRevokeRuleCommands({ rules, onRevoke: props.onRevoke });
  if (!rules.length && !revoked?.length) {
    return <Nothing kind="empty" placement="block" title="No rules yet" />;
  }
  return (
    <ul className="meridian-remembered-rules__list">
      {rules.map((rule) => {
        const failure = props.failures?.get(rule.ruleId);
        return (
          <li key={rule.ruleId} className="meridian-remembered-rules__row">
            <RuleLine scope={rule.scope} subject={approvalSubject(rule)} />
            <button
              type="button"
              className="meridian-clickable-word"
              aria-description={ruleLabel(rule)}
              onClick={() => props.onRevoke(rule.ruleId, "row")}
            >
              Revoke
            </button>
            {failure && <InlineRefusal {...failure} isQuiet attempt={failure} />}
            {rule.scope.kind === "project" ? (
              <span className="meridian-remembered-rules__timing">
                Applies from the next tool call
              </span>
            ) : null}
          </li>
        );
      })}
      {revoked?.map((change) => (
        <li key={JSON.stringify(change)} className="meridian-remembered-rules__row">
          <RuleLine scope={change.scope} />
          <span className="meridian-remembered-rules__timing">{WAITING_CHANGE_LINE}</span>
        </li>
      ))}
    </ul>
  );
}

function RuleLine({
  scope,
  subject = scope.pattern,
}: {
  readonly scope: RememberedScope;
  readonly subject?: string;
}): React.JSX.Element {
  return (
    <span className="meridian-remembered-rules__line">
      {RULE_SENSE_LABELS[scope.sense]} <WireFigure value={subject} truncate />
      {" · "}
      {RULE_SCOPE_LABELS[scope.kind]}
    </span>
  );
}
