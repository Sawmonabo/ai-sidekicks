// The delivered log a late `session.event.subscribe` reader catches up from. Beats keep
// their authored sequences, which stay monotonic and dense as
// `store/session/sequence-reconciler.ts` requires (it drops anything at or below its cursor as a
// duplicate and records a skip as a gap). Playback leaves the authored script intact.

import type { StoredRowBody } from "@ai-sidekicks/contracts/transcript/content";

import type { ScenarioBeat } from "#fixtures/scenario.js";
import { measureUtf8ByteLength } from "#renderer/lib/text/utf8-byte-length.js";
import type { ProjectedSessionEvent } from "#renderer/store/session/entities/vocabulary.js";

/** One delivered event with the body the fixture daemon stores beside it. */
export interface DeliveredScenarioEvent extends ProjectedSessionEvent {
  readonly storedBody?: StoredRowBody;
}

/** What one scenario playback has delivered. */
export class ScenarioSessionLog {
  readonly #delivered: DeliveredScenarioEvent[] = [];

  /**
   * Everything delivered so far, in log order. A fresh array per call, so a later delivery cannot
   * mutate a batch a store already reconciled.
   */
  public delivered(): readonly DeliveredScenarioEvent[] {
    return [...this.#delivered];
  }

  /** How many frames have been delivered. The engine's catch-up predicate reads this. */
  public get deliveredCount(): number {
    return this.#delivered.length;
  }

  /**
   * Records one batch of scripted beats and returns the recorded copies, so the engine decides
   * what reaches a sink and no sink holds the script's own objects.
   */
  public admitScriptedBeats(beats: readonly ScenarioBeat[]): readonly DeliveredScenarioEvent[] {
    const recorded = beats.map(({ event, storedBody }) => ({
      ...event,
      ...(storedBody === undefined
        ? {}
        : { storedBody: { body: storedBody, byteLength: measureUtf8ByteLength(storedBody) } }),
    }));
    this.#delivered.push(...recorded);
    return recorded;
  }
}
