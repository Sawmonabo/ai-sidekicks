// The terminal-lease scenario: one of a session's shells changing hands, and ending held.
//
// `terminal.control.changed` is a registered event type with a closed reason vocabulary, so the
// lease transitions are wire-true. The shell is listed on `terminal.subscribe` and opens on
// `terminal.output.subscribe` with a short scrollback window; no beat writes to it after.
//
// The script moves the hold every way but a forced take and a closed pane: another device takes the
// shell (a shell has no release control), the holder's connection ends, the command a run holds the
// shell for ends with nobody to hand it back to, a device's first keystroke takes the free shell, a
// run's next command takes it off that device, and the holding run leaves `running`, which hands it
// back. Each is reached as the daemon reaches it: after the run's queued, starting and `running`
// beats, an agent-path take bound to the run and its first command, that command's stored ending
// and the release that follows it, the owner's take, the run's take for its next command off the
// owner, and the run leaving `running`. That last release is the holding run's first transition out
// of `running`.
//
// The lease is per shell and the holder is a device: every transition names its shell, and a
// run's hold names the machine's own device and the run.
//
// The script ends held, on the hand-back to the owner, because the scenario plays to the last
// beat and a named holder is the frame that carries the most.

import type { TerminalControlChangedPayload } from "@ai-sidekicks/contracts/terminal";

import { composeSessionCreatedPayload } from "../data/opening-entries.js";
import {
  composeScenarioInstant,
  composeScriptBeats,
  createRunEntryBuilders,
  newestBeatInstant,
  type ScriptEntry,
} from "../data/script-entries.js";
import { FIXTURE_DEVICE_ID } from "../data/this-device.js";
import { defineScenario, type Scenario, type ScenarioShell } from "../scenario.js";
import { sessionReadReply } from "../data/session-record.js";
import { PROVIDER_LIST_REPLY } from "../data/provider-list.js";

// Who and what the scenario is about: the session, the owner, a second device and the agent's
// run. The wire carries these ids as UUIDs.
const OWNER_ID = FIXTURE_DEVICE_ID;
const OTHER_DEVICE_ID = "019b7b30-0280-79a4-8110-cca0117a0132";
const AGENT_ID = "019b7b30-0280-7a6e-8100-d1a4c1150034";

/** The session whose shell this scenario is about. */
const TERMINAL_SCENARIO_SESSION_ID = "019b7b30-0280-75e5-8510-ada11a5a5555";

/**
 * The shell the lease moves on. The terminal pane names its shell by the session's id until
 * it reads the shell list, so the scenario's shell carries that id.
 */
const TERMINAL_SCENARIO_SHELL_ID = TERMINAL_SCENARIO_SESSION_ID;

/** The shell as its list and output streams open: the test run the agent's command left. */
const TERMINAL_SCENARIO_SHELL: ScenarioShell = {
  terminalId: TERMINAL_SCENARIO_SHELL_ID,
  title: "zsh",
  columns: 80,
  rows: 24,
  scrollback:
    "$ pnpm test\r\n\r\n Test Files  12 passed (12)\r\n      Tests  148 passed (148)\r\n$ ",
};

/** The agent's run; `autoReleasedRunIdle` needs a holding run to bind to. */
const TERMINAL_AGENT_RUN_ID = "019b7b30-0280-7bd1-8110-cca0117a0134";

/** The run's first command, whose ending gives the shell back. */
const TERMINAL_AGENT_COMMAND_ID = "command-pnpm-test";
const TERMINAL_AGENT_OUTPUT_ID = "019b7b30-0280-79a4-8110-cca0117a0175";

/** The run's next command, taken off the owner, holding the shell when the run leaves `running`. */
const TERMINAL_AGENT_NEXT_COMMAND_ID = "command-pnpm-lint";

/**
 * The scenario's cast by role, so tests get each id with the role it plays.
 */
interface TerminalScenarioRoles {
  /**
   * The session's owner, at the device this window runs on, which is also the machine
   * the agent's run holds the shell from. Holds the lease at the end.
   */
  readonly owner: string;
  /** The other device the lease changes hands to. */
  readonly otherDevice: string;
  /**
   * The session's lead, whose run's command ending and idling are two of the ways a hold ends.
   * The run binds to
   * the lease, never this id: a run's take names the machine's own device and the run.
   */
  readonly agent: string;
}

/** The scenario's owner, other device and agent, by role. */
export const TERMINAL_SCENARIO_ROLES: TerminalScenarioRoles = {
  owner: OWNER_ID,
  otherDevice: OTHER_DEVICE_ID,
  agent: AGENT_ID,
};

// Wall-clock instant the frozen clock reports as "now" at tick zero. `Date.UTC` names the
// fields, so the instant never depends on the host's zone the way a zone-less parsed stamp does.
const TERMINAL_SCENARIO_STARTED_AT_MILLISECONDS: number = Date.UTC(2026, 0, 1, 16, 40, 0, 0);

const TERMINAL_SCENARIO_STARTED_AT_ISO: string = composeScenarioInstant(
  TERMINAL_SCENARIO_STARTED_AT_MILLISECONDS,
  0,
);

// The stem row ids are minted from; `composeScriptBeats` completes it with the beat's position.
const TERMINAL_EVENT_ID_STEM = "019b7b30-0280-7ea1-8110-e5e0d115";

/** What one lease transition says. The payload members are the wire's own. */
interface TerminalLeaseTransitionInput {
  readonly atMs: number;
  /** The device holding the shell after this transition; an explicit `null` is the free lease. */
  readonly holderDeviceId: string | null;
  /** The run holding the shell after this transition, on a run's take only. */
  readonly holderRunId?: string;
  /** The run's command holding the shell, named whenever the run is. */
  readonly holderCommandId?: string;
  readonly holderOutputId?: string;
  readonly previousHolderDeviceId: string | null;
  readonly reason: TerminalControlChangedPayload["reason"];
  /** The shell's lease version after this transition: one more for every change of holder. */
  readonly leaseVersion: number;
  /** Omitted for a take the daemon's own lease authority performed. */
  readonly actorId?: string;
}

// One `terminal.control.changed` entry, so the hand-off sequence reads as a table.
function leaseTransitionEntry(transition: TerminalLeaseTransitionInput): ScriptEntry {
  return {
    atMs: transition.atMs,
    kind: "terminal.control.changed",
    ...(transition.actorId === undefined ? {} : { actorId: transition.actorId }),
    payload: {
      sessionId: TERMINAL_SCENARIO_SESSION_ID,
      terminalId: TERMINAL_SCENARIO_SHELL_ID,
      holderDeviceId: transition.holderDeviceId,
      ...(transition.holderRunId === undefined ? {} : { holderRunId: transition.holderRunId }),
      ...(transition.holderCommandId === undefined
        ? {}
        : {
            holderCommandId: transition.holderCommandId,
            holderOutputId: transition.holderOutputId,
          }),
      previousHolderDeviceId: transition.previousHolderDeviceId,
      reason: transition.reason,
      leaseVersion: transition.leaseVersion,
    },
  };
}

const run = createRunEntryBuilders(TERMINAL_SCENARIO_SESSION_ID);

const TERMINAL_LEASE_SCRIPT: readonly ScriptEntry[] = [
  {
    atMs: 0,
    kind: "session.created",
    actorId: OWNER_ID,
    // The lead born with the session is the agent that later takes the shell. The payload
    // carries no state transition; `session.activated` below reaches `active`.
    payload: composeSessionCreatedPayload({
      sessionId: TERMINAL_SCENARIO_SESSION_ID,
      shape: "project",
      openedBy: OWNER_ID,
      lead: {
        agentId: AGENT_ID,
        name: "Builder",
        providerName: "codex",
        modelId: "gpt-5.6-luna",
      },
      createdAt: TERMINAL_SCENARIO_STARTED_AT_ISO,
    }),
  },
  {
    atMs: 30,
    kind: "session.activated",
    actorId: OWNER_ID,
    payload: {
      sessionId: TERMINAL_SCENARIO_SESSION_ID,
      previousState: "provisioning",
      newState: "active",
      actor: OWNER_ID,
    },
  },
  leaseTransitionEntry({
    atMs: 1200,
    leaseVersion: 1,
    holderDeviceId: OTHER_DEVICE_ID,
    previousHolderDeviceId: null,
    reason: "taken",
    actorId: OTHER_DEVICE_ID,
  }),
  leaseTransitionEntry({
    atMs: 1800,
    leaseVersion: 2,
    holderDeviceId: null,
    previousHolderDeviceId: OTHER_DEVICE_ID,
    reason: "autoReleasedDisconnect",
    actorId: OTHER_DEVICE_ID,
  }),
  // The person who started the run, not the agent. `previousState` is absent because a queued
  // run is being born.
  run.transition(TERMINAL_AGENT_RUN_ID, {
    atMs: 3000,
    runVersion: 1,
    newState: "queued",
    agentId: AGENT_ID,
    actorId: OWNER_ID,
  }),
  // No actor: the daemon moves a run through its own states.
  run.transition(TERMINAL_AGENT_RUN_ID, {
    atMs: 3100,
    runVersion: 2,
    previousState: "queued",
    newState: "starting",
  }),
  run.transition(TERMINAL_AGENT_RUN_ID, {
    atMs: 3200,
    runVersion: 3,
    previousState: "starting",
    newState: "running",
  }),
  // The run's take has no actor on purpose: it goes through the daemon's own lease authority.
  // The holder is the machine's own device, with the run and its command named beside it.
  leaseTransitionEntry({
    atMs: 3300,
    leaseVersion: 3,
    holderDeviceId: OWNER_ID,
    holderRunId: TERMINAL_AGENT_RUN_ID,
    holderCommandId: TERMINAL_AGENT_COMMAND_ID,
    holderOutputId: TERMINAL_AGENT_OUTPUT_ID,
    previousHolderDeviceId: null,
    reason: "taken",
  }),
  // The command's stored ending, which the release below follows.
  {
    atMs: 3400,
    kind: "agent.command.ended",
    payload: {
      sessionId: TERMINAL_SCENARIO_SESSION_ID,
      runId: TERMINAL_AGENT_RUN_ID,
      commandId: TERMINAL_AGENT_COMMAND_ID,
      outputId: TERMINAL_AGENT_OUTPUT_ID,
      ending: "finished",
      exitCode: 0,
      durationMs: 100,
    },
  },
  leaseTransitionEntry({
    atMs: 3450,
    leaseVersion: 4,
    holderDeviceId: null,
    previousHolderDeviceId: OWNER_ID,
    reason: "autoReleasedCommandEnded",
  }),
  // The owner's first keystroke into the free shell takes it.
  leaseTransitionEntry({
    atMs: 3480,
    leaseVersion: 5,
    holderDeviceId: OWNER_ID,
    previousHolderDeviceId: null,
    reason: "taken",
    actorId: OWNER_ID,
  }),
  // The run's next command takes the idle shell off the owner, whose hold is kept aside.
  leaseTransitionEntry({
    atMs: 3500,
    leaseVersion: 6,
    holderDeviceId: OWNER_ID,
    holderRunId: TERMINAL_AGENT_RUN_ID,
    holderCommandId: TERMINAL_AGENT_NEXT_COMMAND_ID,
    holderOutputId: "019b7b30-0280-79a4-8110-cca0117a0176",
    previousHolderDeviceId: OWNER_ID,
    reason: "taken",
  }),
  // The holding run's first transition out of `running`, which the release below follows.
  run.transition(TERMINAL_AGENT_RUN_ID, {
    atMs: 3600,
    runVersion: 4,
    previousState: "running",
    newState: "completed",
  }),
  // The release hands the shell back to the owner, and the script ends held.
  leaseTransitionEntry({
    atMs: 3700,
    leaseVersion: 7,
    holderDeviceId: OWNER_ID,
    previousHolderDeviceId: OWNER_ID,
    reason: "autoReleasedRunIdle",
  }),
];

/** The id of the terminal-lease scenario. */
export const TERMINAL_LEASE_SCENARIO_ID = "terminal-lease";

/** A shell changing hands between two devices and an agent run, ending held by the owner. */
export const TERMINAL_LEASE_SCENARIO: Scenario = defineScenario(
  {
    id: TERMINAL_LEASE_SCENARIO_ID,
    label: "Lease changing hands",
    purpose:
      "One of the session's shells moving between two of the user's devices and an agent " +
      "run — taken by another device and freed when its connection ends, taken on the agent " +
      "path for the run's first command and freed when that command ends, taken by the " +
      "owner's first keystroke, taken off the owner for the run's next command, and handed " +
      "back when the run completes, so each release follows the acquisition it releases — and " +
      "ending held. The shell opens on its scrollback window.",
    sessionId: TERMINAL_SCENARIO_SESSION_ID,
    startedAtIso: TERMINAL_SCENARIO_STARTED_AT_ISO,
    shells: [TERMINAL_SCENARIO_SHELL],
  },
  () => {
    const beats = composeScriptBeats({
      sessionId: TERMINAL_SCENARIO_SESSION_ID,
      eventIdStem: TERMINAL_EVENT_ID_STEM,
      startedAtMs: TERMINAL_SCENARIO_STARTED_AT_MILLISECONDS,
      entries: TERMINAL_LEASE_SCRIPT,
    });
    return {
      beats,
      replies: [
        PROVIDER_LIST_REPLY,
        sessionReadReply({
          sessionId: TERMINAL_SCENARIO_SESSION_ID,
          state: "active",
          shape: "project",
          createdAt: TERMINAL_SCENARIO_STARTED_AT_ISO,
          updatedAt: newestBeatInstant(beats),
          beats,
        }),
      ],
    };
  },
);
