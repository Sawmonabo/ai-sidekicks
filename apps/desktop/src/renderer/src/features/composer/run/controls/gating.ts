// Which run controls a run offers. None is gated on a driver capability: pause, resume and
// interrupt are the daemon's own, so no capability reading can take a control off a run. This only
// projects what the run's state admits; a control offered can still be refused by the daemon.

import type { RunState } from "@ai-sidekicks/contracts/run/state";

import { isLiveRunState } from "#renderer/services/daemon/wire/identifiers.js";
import { type RunControl } from "./services/dispatch.js";

/** A steer needs words and a model retry needs a live offer and confirmation. */
export type PaletteRunControl = Exclude<RunControl, "steer" | "fasterModelRetry">;

/**
 * The controls a run in `state` offers, decided in one place so the palette and the row cannot
 * disagree. A pending pause can be released before the current step finishes.
 */
export function offeredRunControls(
  state: RunState,
  locked = false,
  isChild = false,
): readonly PaletteRunControl[] {
  // A second Interrupt stays on the same child. It never widens to the lead or descendants.
  if (isChild && state === "interrupted") return ["interrupt"];
  if (!isLiveRunState(state)) {
    return [];
  }
  if (state === "paused" || state === "pausing")
    return locked ? ["interrupt"] : ["resume", "interrupt"];
  return state === "running" ? ["pause", "interrupt"] : ["interrupt"];
}
