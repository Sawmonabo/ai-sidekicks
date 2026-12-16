// The lead's live run as the run controls act on it, read off where the composer is addressed and
// the session's run partition. The palette's rows read it where they are contributed, and a
// waiting message's `Send now` reads it from the store at the press.

import { readRunState } from "#renderer/services/daemon/wire/identifiers.js";
import type { StoredEntity } from "#renderer/store/session/entities/vocabulary.js";
import type { ComposerTarget } from "../../target.js";
import type { RunControlCommandRun } from "./contributions/commands.js";

/**
 * The run `target` addresses, with its state and version, or `undefined` while the composer
 * addresses the session or the stream has not yet described the run's state and version.
 */
export function leadRunOf(
  target: ComposerTarget,
  runs: Readonly<Record<string, StoredEntity>>,
): RunControlCommandRun | undefined {
  return runForControls(target.kind === "run" ? runs[target.targetRunId] : undefined);
}

/** Project one known run, even after its lead stopped addressing it. */
export function runForControls(
  addressedRun: StoredEntity | undefined,
): RunControlCommandRun | undefined {
  const state = addressedRun?.state === undefined ? undefined : readRunState(addressedRun.state);
  const runVersion: unknown = addressedRun?.body?.["runVersion"];
  return addressedRun === undefined || state === undefined || typeof runVersion !== "number"
    ? undefined
    : { runId: addressedRun.id, runVersion, state };
}
