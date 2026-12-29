// Ctrl+B moves what the lead waits on to the background: the chord runs the composer's command,
// the command asks the mounted composer, and the ask sends one background request for each command
// the provider offers to move and each foreground helper of the lead, naming the session and that
// one target. The chord is bound only while something can move; otherwise the press stays the
// message line's. The chord is the Keyboard row's: a rebinding moves the act, and recording another
// act onto Ctrl+B is refused in the row's own words.

import { afterEach, describe, expect, it, vi } from "vitest";

import type { AgentId } from "@ai-sidekicks/contracts/agent/definition";
import type { ChildHandle } from "@ai-sidekicks/contracts/agent/tree";
import type { CommandId, RunningCommand } from "@ai-sidekicks/contracts/command";
import type { ChildRunHead, ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import type { RunId } from "@ai-sidekicks/contracts/run/id";
import type { RunState } from "@ai-sidekicks/contracts/run/state";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { MAC_KEYBOARD_CONVENTION } from "#renderer/lib/chord/convention/mac.js";
import { CommandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import { CommandRegistry } from "#renderer/registries/commands/registry.js";
import {
  composeEffectiveBindings,
  refuseCandidateChord,
} from "#renderer/registries/keybindings/overrides/effective-bindings.js";
import { KeybindingTable } from "#renderer/registries/keybindings/table.js";
import {
  focusChildBackground,
  moveToBackground,
  publishCanMoveToBackground,
  readCanMoveToBackground,
  subscribeToBackgroundRequests,
  type LeadForeground,
} from "./background-requests.js";
import {
  COMPOSER_FOCUS_COMMAND_ID,
  MOVE_TO_BACKGROUND_COMMAND_ID,
  registerComposerCommands,
} from "./contributions/commands.js";
import { registerComposerKeybindings } from "./contributions/keybindings.js";

const SESSION_ID = "8f1c2c3e-5c6a-4a19-9f5f-1d2b3c4d5e6f" as SessionId;
const LEAD_RUN_ID = "2b3c4d5e-6f7a-4b1c-9d2e-4f5a6b7c8d9e" as RunId;
const CHILD_RUN_ID = "3c4d5e6f-7a8b-4c2d-8e3f-5a6b7c8d9e0f" as RunId;

/** One running command in `runId`, waited on, that the provider offers to move or not. */
function commandRunning(
  commandId: string,
  canMoveToBackground: boolean,
  runId: RunId = LEAD_RUN_ID,
): RunningCommand {
  return {
    commandId: commandId as CommandId,
    outputId: (canMoveToBackground
      ? "42c45f86-6d6d-4628-8d41-f442ff0504c2"
      : "42c45f86-6d6d-4628-8d41-f442ff0504c3") as RunningCommand["outputId"],
    runId,
    name: "pnpm test",
    startedAt: "2026-11-09T10:00:00.000Z" as RunningCommand["startedAt"],
    waitingInForeground: true,
    canMoveToBackground,
    outputHeld: canMoveToBackground,
    acceptsInput: false,
    waitingForInput: false,
    echoOff: false,
  };
}

/** A provider's helper in `runId`, under the helper `parentChildHandle` names when one does. */
function helper(
  runId: RunId,
  childHandle: string,
  state: RunState,
  isInBackground: boolean,
  parentChildHandle?: string,
): ChildRunLink {
  return {
    kind: "providerChild",
    runVersion: 1,
    childRunId: "4c4d5e6f-7a8b-4c2d-8e3f-5a6b7c8d9e1f" as RunId,
    runId,
    childHandle: childHandle as ChildHandle,
    ...(parentChildHandle === undefined
      ? {}
      : { parentChildHandle: parentChildHandle as ChildHandle }),
    state,
    isInBackground,
    head: headUnderLead(),
  };
}

/** A running child's head with the lead as its whole ancestry; the move reads none of it. */
function headUnderLead(): ChildRunHead {
  return {
    providerName: "claude" as ChildRunHead["providerName"],
    canSteer: true,
    agentName: null,
    ask: null,
    task: null,
    modelId: "claude-opus",
    toolCount: 0,
    tokens: 0,
    spendUsdMicros: 0,
    startedAt: "2026-11-09T10:00:00.000Z" as ChildRunHead["startedAt"],
    endedAt: null,
    activity: null,
    result: null,
    failureReason: null,
    ancestry: [{ kind: "agent", agentId: LEAD_AGENT_ID }],
  };
}

const LEAD_AGENT_ID = "5e6f7a8b-9c0d-4e4f-8a5b-7c8d9e0f1a2b" as AgentId;

/** A child run of the lead, whose own helpers are its own and never the lead's. */
const CHILD_RUN: ChildRunLink = {
  kind: "run",
  commandProvider: "claude" as ChildRunHead["providerName"],
  bindingRevision: "a".repeat(64),
  runVersion: 1,
  childHandle: "docs" as ChildHandle,
  childRunId: CHILD_RUN_ID,
  parentRunId: LEAD_RUN_ID,
  agentId: "4d5e6f7a-8b9c-4d3e-9f4a-6b7c8d9e0f1a" as AgentId,
  state: "running",
  head: headUnderLead(),
};

/** Links that hold no wait of the lead's: helpers moved, finished, nested or a child's. */
const LINKS_NOT_WAITED_ON: readonly ChildRunLink[] = [
  helper(LEAD_RUN_ID, "toolu_moved", "running", true),
  helper(LEAD_RUN_ID, "toolu_done", "completed", false),
  helper(LEAD_RUN_ID, "toolu_nested", "running", false, "toolu_explore"),
  CHILD_RUN,
  helper(CHILD_RUN_ID, "toolu_childs", "running", false),
];

const stopListening: (() => void)[] = [];
afterEach(() => {
  for (const stop of stopListening.splice(0)) {
    stop();
  }
  publishCanMoveToBackground(false);
});

/** A window's command registry holding the composer's commands and shipped chords. */
function composerRegistries(): {
  readonly commandRegistry: CommandRegistry;
  readonly contributions: CommandContributionRegistry;
} {
  const commandRegistry = new CommandRegistry();
  const contributions = new CommandContributionRegistry(commandRegistry);
  registerComposerCommands(contributions);
  registerComposerKeybindings(contributions);
  return { commandRegistry, contributions };
}

/** A press of `key` with Ctrl held, as the message line receives it. */
interface ControlPress {
  readonly key: string;
  readonly code: string;
}

const CONTROL_B: ControlPress = { key: "b", code: "KeyB" };

/**
 * A Ctrl press in the message line, Ctrl+B unless named, through a binding table over the
 * composer's chords with `rebinding` put on `Move to background` the way a Keyboard row puts it.
 */
function pressInLine(
  foreground: LeadForeground,
  send: (request: unknown) => void,
  controlPress: ControlPress = CONTROL_B,
  rebinding?: string,
): KeyboardEvent {
  const { commandRegistry, contributions } = composerRegistries();
  const table = new KeybindingTable({
    registry: commandRegistry,
    readContext: () => ({
      sessionActive: true,
      commandCanMoveToBackground: readCanMoveToBackground(),
    }),
  });
  table.setBindings(
    composeEffectiveBindings(
      contributions.keyBindings(),
      rebinding === undefined ? {} : { [MOVE_TO_BACKGROUND_COMMAND_ID]: rebinding },
    ),
  );
  stopListening.push(
    subscribeToBackgroundRequests(() => {
      moveToBackground(SESSION_ID, foreground, send);
    }),
  );
  const line = document.createElement("textarea");
  document.body.append(line);
  const press = new KeyboardEvent("keydown", {
    key: controlPress.key,
    code: controlPress.code,
    ctrlKey: true,
    bubbles: true,
    cancelable: true,
  });
  const stopTable = table.install(line);
  line.dispatchEvent(press);
  stopTable();
  line.remove();
  return press;
}

/** One command the provider offers to move beside one it does not, and no helper. */
const COMMANDS_ONLY: LeadForeground = {
  bridgeWaits: [],
  leadRunId: LEAD_RUN_ID,
  commands: [commandRunning("cmd-tests", true), commandRunning("cmd-build", false)],
  children: [],
  canMoveHelpers: true,
};

describe("Ctrl+B — move to background", () => {
  it("sends the background request with the running command's id when the chord is pressed", () => {
    // Mutation: dropping the command's `canMoveToBackground` gate sends `cmd-build`, which the
    // provider does not offer to move; any member beyond the session and the command fails the
    // equality.
    publishCanMoveToBackground(true);
    const send = vi.fn();

    const press = pressInLine(COMMANDS_ONLY, send);

    expect(press.defaultPrevented).toBe(true);
    expect(send).toHaveBeenCalledTimes(1);
    expect(send).toHaveBeenCalledWith({
      sessionId: SESSION_ID,
      target: {
        kind: "command",
        commandId: "cmd-tests",
        outputId: "42c45f86-6d6d-4628-8d41-f442ff0504c2",
      },
    });
  });

  it("sends the foreground helper's target when the lead waits on a helper and on no command", () => {
    // Mutation: dropping any one of the helper gates (in the background, ended, under another
    // helper, inside a child run) sends a second request; the equality pins the helper's own run
    // and handle.
    publishCanMoveToBackground(true);
    const send = vi.fn();

    const press = pressInLine(
      {
        leadRunId: LEAD_RUN_ID,
        commands: [commandRunning("cmd-build", false)],
        bridgeWaits: [],
        children: [helper(LEAD_RUN_ID, "toolu_explore", "running", false), ...LINKS_NOT_WAITED_ON],
        canMoveHelpers: true,
      },
      send,
    );

    expect(press.defaultPrevented).toBe(true);
    expect(send).toHaveBeenCalledTimes(1);
    expect(send).toHaveBeenCalledWith({
      sessionId: SESSION_ID,
      target: { kind: "helper", runId: LEAD_RUN_ID, childHandle: "toolu_explore" },
    });

    send.mockClear();
    const link = helper(LEAD_RUN_ID, "child", "running", false, "parent");
    stopListening.push(focusChildBackground(link, true, send, []));
    expect(pressInLine(COMMANDS_ONLY, send).defaultPrevented).toBe(true);
    expect(send).toHaveBeenCalledExactlyOnceWith({
      kind: "helper",
      runId: LEAD_RUN_ID,
      childHandle: "child",
    });
  });

  it("answers a rebound chord in the composer and leaves Ctrl+B to the line", () => {
    // Mutation: a second hard-coded Ctrl+B beside the row's binding still takes Ctrl+B after the
    // rebinding; a binding that ignores the row's chord never answers Ctrl+J.
    publishCanMoveToBackground(true);
    const send = vi.fn();

    const reboundPress = pressInLine(
      COMMANDS_ONLY,
      send,
      { key: "j", code: "KeyJ" },
      "Control+KeyJ",
    );
    expect(reboundPress.defaultPrevented).toBe(true);
    expect(send).toHaveBeenCalledTimes(1);

    const controlB = pressInLine(COMMANDS_ONLY, send, CONTROL_B, "Control+KeyJ");
    expect(controlB.defaultPrevented).toBe(false);
    expect(send).toHaveBeenCalledTimes(1);
  });

  it("refuses recording another act onto Ctrl+B in the row's own words", () => {
    // Mutation: a refusal built from the holder's title alone reads `opens Move to background`.
    const { commandRegistry, contributions } = composerRegistries();

    const refusal = refuseCandidateChord({
      defaults: contributions.keyBindings(),
      overrides: {},
      commandId: COMPOSER_FOCUS_COMMAND_ID,
      chord: "Control+KeyB",
      readCommand: (commandId) => commandRegistry.get(commandId),
      convention: MAC_KEYBOARD_CONVENTION,
    });

    expect(refusal).toMatchObject({
      code: "chord-taken",
      detail: "⌃B already moves to the background.",
    });
  });

  it("leaves Ctrl+B to the line while nothing can move", () => {
    // Mutation: dropping `commandCanMoveToBackground` from the binding's `when` takes the press
    // from the line (the caret's Ctrl+B) even though nothing can move.
    const send = vi.fn();

    const press = pressInLine(COMMANDS_ONLY, send);

    expect(press.defaultPrevented).toBe(false);
    expect(send).not.toHaveBeenCalled();
  });

  it("sends nothing where no running command and no helper of the lead is in the foreground", () => {
    // Mutation: dropping the provider's helper flag sends the foreground helper; dropping the
    // lead run check on commands sends the child's command.
    const send = vi.fn();

    moveToBackground(
      SESSION_ID,
      {
        leadRunId: LEAD_RUN_ID,
        commands: [
          commandRunning("cmd-build", false),
          commandRunning("cmd-childs", true, CHILD_RUN_ID),
        ],
        bridgeWaits: [],
        children: LINKS_NOT_WAITED_ON,
        canMoveHelpers: true,
      },
      send,
    );
    moveToBackground(
      SESSION_ID,
      {
        leadRunId: LEAD_RUN_ID,
        commands: [],
        bridgeWaits: [],
        children: [helper(LEAD_RUN_ID, "toolu_explore", "running", false)],
        canMoveHelpers: false,
      },
      send,
    );

    expect(send).not.toHaveBeenCalled();
  });
});
