import type { ReadChildRunLinks } from "#renderer/services/daemon/child-run-links.js";
import type { StopAllChildRuns } from "#renderer/services/daemon/child-run-stop.js";

/** The daemon calls the Sidekicks pane makes. Held stable by the caller. */
export interface AgentsPaneCalls {
  readonly readChildRunLinks: ReadChildRunLinks;
  readonly stopAllChildRuns: StopAllChildRuns;
}
