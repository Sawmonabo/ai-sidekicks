// A fixture launch as it crosses from the main process into a window.
//
// Main checks `--fixture <scenario>` and `--session <session-id>` against the scenario catalog
// and hands the result to the window as renderer switches through
// `webPreferences.additionalArguments`. The preload reads them off its own `process.argv` and
// exposes the launch to the page, where `services/platform/live-bridge.ts` reads it. Both
// spellings, the switches and the page property, live here once.

import { readSwitchValue } from "./renderer-switch.js";

/** A checked fixture launch: the scenario a window plays and, optionally, the session it opens. */
export interface FixtureLaunch {
  readonly scenarioId: string;
  readonly sessionId?: string;
  readonly endurance?: true;
}

/**
 * The page property the preload exposes a launch on. Distinctive so the release-absence sweep
 * can prove a shipped bundle free of it by searching for the string.
 */
export const FIXTURE_LAUNCH_GLOBAL = "__fixtureLaunch__";

/** Private launch option for the endurance tier's workloads. */
export const ENDURANCE_OPTION = "sidekicks-endurance";
const ENDURANCE_SWITCH = `--${ENDURANCE_OPTION}=`;
const SCENARIO_SWITCH = "--sidekicks-fixture-scenario=";
const SESSION_SWITCH = "--sidekicks-fixture-session=";

/** The renderer switches that carry a launch into a window; each value is URI-encoded. */
export function fixtureLaunchSwitches(launch: FixtureLaunch): string[] {
  if (launch.endurance) return [`${ENDURANCE_SWITCH}${encodeURIComponent(launch.scenarioId)}`];
  const scenarioSwitch = `${SCENARIO_SWITCH}${encodeURIComponent(launch.scenarioId)}`;
  return launch.sessionId === undefined
    ? [scenarioSwitch]
    : [scenarioSwitch, `${SESSION_SWITCH}${encodeURIComponent(launch.sessionId)}`];
}

/** The launch a window's switches carry, or `undefined` for a window started without one. */
export function readFixtureLaunchSwitches(argv: readonly string[]): FixtureLaunch | undefined {
  const workload = readSwitchValue(argv, ENDURANCE_SWITCH);
  if (workload !== undefined) return { scenarioId: workload, endurance: true };
  const scenarioId = readSwitchValue(argv, SCENARIO_SWITCH);
  if (scenarioId === undefined) {
    return undefined;
  }
  const sessionId = readSwitchValue(argv, SESSION_SWITCH);
  return sessionId === undefined ? { scenarioId } : { scenarioId, sessionId };
}
