import { act, fireEvent, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import { SECOND_RULE_ID, renderGrants, rule } from "../remembered-rule.test-support.js";
import { commandRegistry } from "#renderer/registries/commands/registry.js";

describe("revoking a remembered rule", () => {
  it("revokes each named rule in one press from its own row or the palette", () => {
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
    expect(onRevoke.mock.calls).toStrictEqual([[rule().ruleId, "row"]]);

    const command = commandRegistry.get(`approvals.ruleRevoke.${SECOND_RULE_ID}`);
    expect(command?.title).toBe("Revoke · Block api.example.com · this project");
    act(() => {
      command?.run();
    });
    expect(onRevoke.mock.calls).toStrictEqual([
      [rule().ruleId, "row"],
      [SECOND_RULE_ID, "palette"],
    ]);
  });
});
