// The rules in force: each row reads what the rule does, and they revoke in two steps. A
// block read as an allow, or a first click that mutated, would be invisible until it mattered.

import { act, fireEvent, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import { SECOND_RULE_ID, renderGrants, rule } from "../remembered-rule.test-support.js";
import { commandRegistry } from "#renderer/registries/commands/registry.js";

describe("revoking a remembered rule", () => {
  it("cancels without writing and revokes only the rule selected from the palette", () => {
    const onRevoke = vi.fn();
    renderGrants({
      rules: [
        rule(),
        rule({
          ruleId: SECOND_RULE_ID,
          scope: { kind: "project", pattern: "api.example.com", sense: "block" },
        }),
      ],
      onRevoke,
    });
    const [allow, block] = screen.getAllByRole("listitem");
    expect(allow?.textContent).toContain("Allow pnpm test · this session");
    expect(block?.textContent).toContain("Block api.example.com · this project");

    fireEvent.click(screen.getAllByRole("button", { name: "Revoke" })[0]!);
    expect(onRevoke).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Keep it" }));
    expect(onRevoke).not.toHaveBeenCalled();

    const command = commandRegistry.get(`approvals.ruleRevoke.${SECOND_RULE_ID}`);
    act(() => {
      command?.run();
    });
    expect(onRevoke).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Revoke it" }));
    expect(onRevoke.mock.calls).toStrictEqual([[SECOND_RULE_ID]]);
  });
});
