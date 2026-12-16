// The rule in force every Rules suite starts from, held to the contract's check so no suite
// asserts against a rule the daemon could not send, and the one render of the list the suites
// drive.

import { render } from "@testing-library/react";

import { validateRememberedRule, type RememberedRule } from "@ai-sidekicks/contracts/approval";

import type { RevokeRuleCommandInput } from "./contributions/commands.js";
import { RememberedRules } from "./components/RememberedRules.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";

/** The id of the first rule a suite lists. */
const FIRST_RULE_ID = "019b7a33-3300-7e01-8110-d1a4c1150581";
/** The id of the second rule a suite lists. */
export const SECOND_RULE_ID = "019b7a33-3300-7e01-8120-d1a4c1150582";

/** One session allow on `pnpm test`, with the members named in `overrides` replaced. */
export function rule(overrides: Readonly<Record<string, unknown>> = {}): RememberedRule {
  const candidate: unknown = {
    ruleId: FIRST_RULE_ID,
    category: "toolExecution",
    scope: { kind: "session", pattern: "pnpm test", sense: "allow" },
    grantedAt: "2026-01-01T10:00:00.000Z",
    ...overrides,
  };
  if (!validateRememberedRule(candidate)) {
    throw new Error(
      `not a rule the daemon sends: ${JSON.stringify(validateRememberedRule.errors)}`,
    );
  }
  return candidate;
}

/** Mount both the command contribution and its visible list. */
export function renderGrants(options: RevokeRuleCommandInput): void {
  render(<RememberedRules {...options} />, { wrapper: LiveAnnouncerProvider });
}
