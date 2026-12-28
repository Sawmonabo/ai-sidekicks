// A scenario: the script the fixture bridge plays, held as data.
//
// An ordered script of events with the millisecond each is due, plus canned replies for
// request/response calls. Being data, it can be asserted against (a tier pins a frame by
// advancing to an exact tick) and cannot reach the network or the clock.
//
// `services/daemon/engine.fixture.ts` plays a scenario, and
// `services/daemon/scenario/reply.fixture.ts` owns how one reply settles. A scenario's script is
// composed when it is first read, so a launch builds only the script it plays.

import type { DiffFile, GitDiffFrame, GitDiffReadRequest } from "@ai-sidekicks/contracts/git/local";
import type { UpdateState } from "#shared/preload-api.js";

import type { ProjectedSessionEvent } from "#renderer/store/session/entities/vocabulary.js";
import type {
  ScenarioOpeningNotice,
  ScenarioReply,
} from "#renderer/services/daemon/scenario/reply.fixture.js";

/** One scripted event and the tick it is due at, measured from scenario start. */
export interface ScenarioBeat {
  readonly atMs: number;
  readonly event: ProjectedSessionEvent;
  /** The complete body the session stream and transcript reads share, outside the event payload. */
  readonly storedBody?: string;
}

/**
 * One shell of the scenario's session: what `terminal.subscribe` lists and the scrollback window
 * `terminal.output.subscribe` opens with. Its holder and lease version are read off the delivered
 * log's newest `terminal.control.changed` beat for it.
 */
export interface ScenarioShell {
  readonly terminalId: string;
  /** Its tab's title. */
  readonly title: string;
  /** The columns and rows the window was last drawn at. */
  readonly columns: number;
  readonly rows: number;
  /** The window's text, sent as its UTF-8 bytes. */
  readonly scrollback: string;
}

/** The existing Git patch data behind a scenario's subscription and page replies. */
export interface ScenarioComparison extends Omit<
  GitDiffFrame,
  "fileCount" | "commitCount" | "bandCount" | "additions" | "deletions"
> {
  readonly files: readonly (DiffFile & { readonly patch?: string; readonly firstLine?: number })[];
}

/** A scripted session: the beats it plays and the replies it answers with. */
export interface Scenario {
  readonly id: string;
  /** A short name, not a sentence. */
  readonly label: string;
  /** What this scenario is for, so a reader knows which to reach for. */
  readonly purpose: string;
  /** Earlier sessions already present when this session starts to play. */
  readonly history?: readonly Scenario[];
  readonly sessionId: string;
  readonly beats: readonly ScenarioBeat[];
  readonly replies: readonly ScenarioReply[];
  /** The frames streams open with, where the daemon sends one first. */
  readonly openingNotices?: readonly ScenarioOpeningNotice[];
  readonly comparison?: {
    readonly select: (request: GitDiffReadRequest) => ScenarioComparison | undefined;
    readonly afterMs?: number;
  };
  /** The session's shells, in tab order; a scenario with none lists nothing. */
  readonly shells?: readonly ScenarioShell[];
  /**
   * What the main process's updater reports, when the scenario states one.
   *
   * The default is a bare `idle` with no `lastCheckedAt`, the state of a fresh install. It
   * is a scenario member rather than a `replies` row because the reply table is keyed by
   * daemon method name, and `update.getState` is not one.
   */
  readonly updaterState?: UpdateState;
  /** Wall-clock instant the frozen clock reports as "now" at tick zero. */
  readonly startedAtIso: string;
}

/** The same session selection for startup validation and playback. */
export function sessionsOf(scenario: Scenario): readonly Scenario[] {
  return [scenario, ...(scenario.history ?? [])];
}

/** A scenario's beats and the replies it answers with, some of which read the beats. */
export type ScenarioScript = Pick<Scenario, "beats" | "replies">;

/**
 * A scenario whose script is composed the first time its beats or replies are read, and kept, so
 * a launch builds the script of the scenario it plays and no other. A spread reads both.
 */
export function defineScenario(
  description: Omit<Scenario, "beats" | "replies">,
  composeScript: () => ScenarioScript,
): Scenario {
  const script = new ComposedScenarioScript(composeScript);
  return {
    ...description,
    get beats(): readonly ScenarioBeat[] {
      return script.read().beats;
    },
    get replies(): readonly ScenarioReply[] {
      return script.read().replies;
    },
  };
}

// A scenario's script, composed on its first read and kept for every later one.
class ComposedScenarioScript {
  readonly #composeScript: () => ScenarioScript;
  #script: ScenarioScript | undefined;

  constructor(composeScript: () => ScenarioScript) {
    this.#composeScript = composeScript;
  }

  read(): ScenarioScript {
    this.#script ??= this.#composeScript();
    return this.#script;
  }
}
