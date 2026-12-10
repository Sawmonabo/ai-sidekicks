// Which run an event payload names. It reads the open record every event carries, so the daemon's
// projection and any client reading raw events file a row under the same run, and fold the same
// events into a run's own facts.
import {
  TRANSCRIPT_OWN_RUN_PAYLOAD_PATHS,
  TRANSCRIPT_TARGET_RUN_PAYLOAD_KEY,
} from "../generated/transcript/row.js";

/**
 * The run a payload belongs to: its own run, else the run it targets, or `undefined` when it names
 * none. An event belongs to a run exactly when this answers a run id.
 */
export function transcriptRunIdOf(
  payload: Readonly<Record<string, unknown>> | undefined,
): string | undefined {
  return transcriptOwnRunIdOf(payload) ?? runIdAt(payload, [TRANSCRIPT_TARGET_RUN_PAYLOAD_KEY]);
}

/**
 * The run a payload names as its own: `runId`, else an ask holder's `runId`, or `undefined` when it
 * names none. An intervention's `targetRunId` files its row under the run it targets but is not
 * that run's own event, so it says nothing of who acts for the run or the state it is in.
 */
export function transcriptOwnRunIdOf(
  payload: Readonly<Record<string, unknown>> | undefined,
): string | undefined {
  for (const path of TRANSCRIPT_OWN_RUN_PAYLOAD_PATHS) {
    const runId = runIdAt(payload, path);
    if (runId !== undefined) {
      return runId;
    }
  }
  return undefined;
}

// The non-empty string `payload` holds at `path`, one object member per step.
function runIdAt(
  payload: Readonly<Record<string, unknown>> | undefined,
  path: readonly string[],
): string | undefined {
  let member: unknown = payload;
  for (const key of path) {
    if (typeof member !== "object" || member === null || Array.isArray(member)) {
      return undefined;
    }
    member = (member as Readonly<Record<string, unknown>>)[key];
  }
  return typeof member === "string" && member.length > 0 ? member : undefined;
}
