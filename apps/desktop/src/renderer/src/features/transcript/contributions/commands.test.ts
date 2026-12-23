// What the transcript's palette commands do when run: each runs its own act, reaches the
// transcript mounted in this window.

import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { KeybindingTable } from "#renderer/registries/keybindings/table.js";
import { commandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import { CommandRegistry, commandRegistry } from "#renderer/registries/commands/registry.js";
import { keybindingOverrides } from "#renderer/registries/keybindings/overrides/store.js";
import { type CommandDefinition } from "#renderer/registries/commands/definition.js";
import {
  MountedTranscript,
  type TranscriptActs,
} from "#renderer/registries/transcript/registry.js";
import { createTranscriptCommands, registerTranscriptCommands } from "./commands.js";
import { TRANSCRIPT_OWNER } from "./screens.js";
import { publishCommandWindow } from "#renderer/registries/commands/command-window.js";

// A command acts in the window used last; the test's document stands in for it.
beforeEach(() => publishCommandWindow(() => document));

/** The acts, each recording that it and only it fired. */
function recordingActs(fired: string[]): TranscriptActs {
  return {
    openFind: () => fired.push("openFind"),
    closeFind: () => fired.push("closeFind"),
    stepFindNext: () => fired.push("stepFindNext"),
    stepFindPrevious: () => fired.push("stepFindPrevious"),
    previousAsk: () => fired.push("previousAsk"),
    nextAsk: () => fired.push("nextAsk"),
    jumpToLatest: () => fired.push("jumpToLatest"),
    foldEveryRun: () => fired.push("foldEveryRun"),
    unfoldEveryRun: () => fired.push("unfoldEveryRun"),
  };
}

function commandById(commands: readonly CommandDefinition[], commandId: string): CommandDefinition {
  const command = commands.find((candidate) => candidate.id === commandId);
  if (command === undefined) {
    throw new Error(`the builder produced no command named ${commandId}`);
  }
  return command;
}

describe("transcript commands — the rows themselves", () => {
  it("runs exactly its own act, and only when run", () => {
    const expectations: readonly (readonly [string, string])[] = [
      ["transcript.find", "openFind"],
      ["transcript.closeFind", "closeFind"],
      ["transcript.findNext", "stepFindNext"],
      ["transcript.findPrevious", "stepFindPrevious"],
      ["transcript.scrollToTail", "jumpToLatest"],
      ["transcript.foldEveryRun", "foldEveryRun"],
      ["transcript.unfoldEveryRun", "unfoldEveryRun"],
    ];
    for (const [commandId, actName] of expectations) {
      const fired: string[] = [];
      commandById(createTranscriptCommands(recordingActs(fired)), commandId).run();
      expect(fired).toStrictEqual([actName]);
    }
  });
});

describe("transcript commands — the fold rows", () => {
  it("are offered only while the window's transcript holds a run group", () => {
    const registry = new CommandRegistry();
    registry.registerAll(createTranscriptCommands(recordingActs([])));
    const offeredFoldRows = (transcriptHoldsRunGroup: boolean): readonly string[] =>
      registry
        .commandsFor({ sessionActive: true, transcriptHoldsRunGroup })
        .map((command) => command.id)
        .filter((commandId) => commandId.endsWith("EveryRun"))
        .sort();
    expect(offeredFoldRows(false)).toStrictEqual([]);
    expect(offeredFoldRows(true)).toStrictEqual([
      "transcript.foldEveryRun",
      "transcript.unfoldEveryRun",
    ]);
  });
});

describe("transcript commands — the contribution reaches the palette and the keyboard", () => {
  /** Contributing an empty set is how a window is left with none of the transcript's rows. */
  function withdrawTranscriptContribution(): void {
    commandContributionRegistry.contribute({
      owner: TRANSCRIPT_OWNER,
      commands: [],
      keyBindings: [],
    });
  }

  afterEach(() => {
    withdrawTranscriptContribution();
  });

  /** A table over the window's real registry and its real chord list. */
  function keyBindingTable(): KeybindingTable {
    const table = new KeybindingTable({
      registry: commandRegistry,
      readContext: () => ({ sessionActive: true, transcriptHoldsRunGroup: false }),
    });
    table.setBindings(keybindingOverrides.snapshot.bindings);
    return table;
  }

  /**
   * Press one chord. `$mod` is Cmd on macOS and Ctrl elsewhere and this case does not care
   * which, so the other modifier is tried when the first press was not consumed.
   */
  function pressModifiedKey(table: KeybindingTable, key: string): boolean {
    return (
      table.handleKeyDown(new KeyboardEvent("keydown", { key, ctrlKey: true })) ||
      table.handleKeyDown(new KeyboardEvent("keydown", { key, metaKey: true }))
    );
  }

  it("opens find on the transcript that is mounted when the chord is pressed", () => {
    // The whole seam in one case: contributed at composition, resolved at press.
    const fired: string[] = [];
    const transcript = new MountedTranscript();
    registerTranscriptCommands(commandContributionRegistry, transcript);
    const adoption = transcript.adopt(recordingActs(fired), document, false);
    expect(pressModifiedKey(keyBindingTable(), "f")).toBe(true);
    expect(fired).toStrictEqual(["openFind"]);
    adoption.release();
  });
});
