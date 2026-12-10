// Where a run stands, read as the renderer needs it.

import { RUN_TERMINAL_STATES, type RunState } from "@ai-sidekicks/contracts/run/state";

/** Whether a run in this state has ended. */
export function isRunSettled(state: RunState): boolean {
  return SETTLED_STATES.has(state);
}

const SETTLED_STATES: ReadonlySet<RunState> = new Set<RunState>(RUN_TERMINAL_STATES);
