import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { RULE_SCOPE_LABELS, RULE_SENSE_LABELS } from "#renderer/lib/approval-vocabulary.js";
import { ruleLabel, type RevokeRuleCommandInput } from "../contributions/commands.js";
import { useRevokeRuleCommands } from "../hooks/useRevokeRuleCommands.js";

import "./RememberedRules.css";

/** The rules still offered in the inspector and the command palette. */
export function RememberedRules(props: RevokeRuleCommandInput): React.JSX.Element {
  useRevokeRuleCommands(props);
  if (!props.rules.length) return <Nothing kind="empty" placement="block" title="No rules yet" />;
  return (
    <ul className="meridian-remembered-rules__list">
      {props.rules.map((rule) => (
        <li key={rule.ruleId} className="meridian-remembered-rules__row">
          <span className="meridian-remembered-rules__line">
            {RULE_SENSE_LABELS[rule.scope.sense]}{" "}
            <WireFigure value={rule.scope.pattern} hoverLabel={rule.scope.pattern} truncate />
            {" · "}
            {RULE_SCOPE_LABELS[rule.scope.kind]}
          </span>
          <button
            type="button"
            className="meridian-clickable-word"
            aria-description={ruleLabel(rule)}
            onClick={() => props.onRevoke(rule.ruleId)}
          >
            Revoke
          </button>
          {rule.scope.kind === "project" ? (
            <span className="meridian-remembered-rules__timing">
              Applies from the next tool call
            </span>
          ) : null}
        </li>
      ))}
    </ul>
  );
}
