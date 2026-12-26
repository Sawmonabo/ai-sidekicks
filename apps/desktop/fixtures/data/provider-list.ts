// The machine's `provider.list` reply, which every scenario answers: the two providers' sections,
// so each screen that reads a provider's name finds it. The sections hold the names, the plan
// word the scripted Codex account's plan reads as, and the least else the contract asks; no place
// has been checked yet and no driver row is declared.

import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type {
  ProviderListResponse,
  ProviderPlanWord,
  ProviderSection,
} from "@ai-sidekicks/contracts/provider/settings";

import type { ScenarioReply } from "#renderer/services/daemon/scenario/reply.fixture.js";

/** The two providers' sections, Claude Code first, then Codex, each plan word its driver's own. */
export const PROVIDER_SECTIONS: readonly ProviderSection[] = [
  providerSection("claude" as ProviderId, "Claude Code", "settings", "claude", false, false, []),
  providerSection("codex" as ProviderId, "Codex", "config file", "codex", true, true, [
    { plan: "team", word: "Business" },
  ]),
];

/** The `provider.list` reply every scenario answers with. */
export const PROVIDER_LIST_REPLY: ScenarioReply = {
  call: "provider.list",
  result: { providers: [...PROVIDER_SECTIONS] } satisfies ProviderListResponse,
};

/**
 * One provider's section, named, with its word for its settings file, its command word, whether
 * its driver emulates a `local` tool-server scope, and its plan words, and otherwise empty.
 */
function providerSection(
  provider: ProviderId,
  name: string,
  settingsFileWord: string,
  commandWord: string,
  allowsExtendedGoalSpelling: boolean,
  isLocalScopeEmulated: boolean,
  planWords: readonly ProviderPlanWord[],
): ProviderSection {
  return {
    provider,
    name,
    commandWord,
    allowsExtendedGoalSpelling,
    settingsFileWord,
    planWords: [...planWords],
    builtInTools: [],
    appSetEnvironmentNames: [],
    mcp: { transports: ["stdio"], configMembers: [], isLocalScopeEmulated },
    skillNameMaxLength: null,
    voiceKinds: [],
    places: [{ installation: null, commandPath: null, checkedAt: null }],
    availableForNewSessions: true,
    helpersAtOnce: null,
    canMoveCommandToBackground: false,
    canMoveHelperToBackground: false,
    canCompactContext: false,
    autoCompactPercent: null,
    rows: [],
    sessionOptions: [],
  };
}
