import { useMemo } from "react";
import { useRegisterCommands } from "#renderer/registries/commands/hooks/useRegisterCommands.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { APPROVAL_COMMAND_GROUP } from "#renderer/lib/approval-vocabulary.js";
import { WHEN_SESSION_ACTIVE } from "#renderer/registries/commands/when-clause/vocabulary.js";
import { ruleLabel, type RevokeRuleCommandInput } from "../contributions/commands.js";

/** Withdraw a command with its rule and ignore a press on a row that has since changed. */
export function useRevokeRuleCommands(input: RevokeRuleCommandInput): void {
  const current = useLatestRef(input);
  // A fresh read of identical rules should not make the palette rebuild its command index.
  const signature = JSON.stringify(input.rules.map((rule) => [rule.ruleId, ruleLabel(rule)]));
  const commands = useMemo(
    () =>
      input.rules.map((rule): CommandDefinition => {
        const label = ruleLabel(rule);
        return {
          id: "approvals.ruleRevoke." + rule.ruleId,
          title: "Revoke · " + label,
          group: APPROVAL_COMMAND_GROUP,
          when: WHEN_SESSION_ACTIVE,
          keywords: ["revoke", "permission", "grant"],
          run: () => {
            const live = current.current.rules.find(
              (candidate) => candidate.ruleId === rule.ruleId,
            );
            if (live !== undefined && ruleLabel(live) === label)
              current.current.onRevoke(live.ruleId, "palette");
          },
        };
      }),
    [signature, current],
  );
  useRegisterCommands("inspector-rules", commands);
}
