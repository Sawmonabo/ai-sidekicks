// The key the run controls hold an in-flight dispatch under: one control per run at a time.

import { structuralKey } from "#renderer/lib/structural-key.js";
import { type RunControl } from "./services/dispatch.js";

/** What one dispatch acts on: a run. */
export interface RunControlSubject {
  readonly runId: string;
}

/** The key one in-flight dispatch is held under: one control per run at a time. */
export function inFlightKeyFor(subject: RunControlSubject, control: RunControl): string {
  return structuralKey([subject.runId, control]);
}
