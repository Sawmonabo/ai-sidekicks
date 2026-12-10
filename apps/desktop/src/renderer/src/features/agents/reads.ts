// The daemon calls behind the Sidekicks pane, the read its child-run links make and the stop its
// `Stop all running` sends, and the saved definitions' read the library takes. How long the links
// read lives is `pane/models.ts`'s concern.

import type { AgentDefinition } from "@ai-sidekicks/contracts/agent/definition";
import type { ReadChildRunLinks } from "#renderer/services/daemon/child-run-links.js";
import type { StopAllChildRuns } from "#renderer/services/daemon/child-run-stop.js";

/** Lists the saved agent definitions. */
export type ListAgentDefinitions = () => Promise<readonly AgentDefinition[]>;

/** The daemon calls the Sidekicks pane makes. Held stable by the caller. */
export interface AgentsPaneCalls {
  readonly readChildRunLinks: ReadChildRunLinks;
  readonly stopAllChildRuns: StopAllChildRuns;
}
