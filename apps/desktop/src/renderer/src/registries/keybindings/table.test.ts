// One listener, however many times the table is installed and disposed. A stale disposer must not
// clear the installed marker, or the next `install` is admitted and every press runs twice; only
// the real table with a real target and press can show this. Inside the terminal on Windows and
// Linux a Ctrl+Alt chord answers on Ctrl+Alt+Shift, and the plain chord reaches the program.

import { describe, expect, it } from "vitest";

import { shortcutKeydown } from "#test/helpers/keydown.js";
import { LINUX_KEYBOARD_CONVENTION } from "#renderer/lib/chord/convention/linux.js";
import { CommandRegistry } from "../commands/registry.js";
import { type Keybinding } from "../commands/keybinding.js";
import { KeybindingTable, type KeybindingTarget } from "./table.js";

/** A chord with no modifiers, so the press needs none. */
const CHORD = "KeyJ";

const COMMAND_ID = "test.jump";

const BINDINGS: readonly Keybinding[] = [{ chord: CHORD, commandId: COMMAND_ID }];

/** One table plus the counter its command increments. */
interface TableUnderTest {
  readonly table: KeybindingTable;
  readonly target: KeybindingTarget & EventTarget;
  /** How many times the bound command has run. */
  runCount: () => number;
}

function buildTable(): TableUnderTest {
  let runs = 0;
  const registry = new CommandRegistry();
  registry.register({
    id: COMMAND_ID,
    title: "Jump somewhere",
    group: "App",
    run: () => {
      runs += 1;
    },
  });
  const table = new KeybindingTable({ registry, readContext: () => ({}) });
  table.setBindings(BINDINGS);
  return { table, target: document.createElement("div"), runCount: () => runs };
}

function pressChord(target: EventTarget): void {
  target.dispatchEvent(shortcutKeydown({ code: CHORD, key: "j" }));
}

describe("KeybindingTable — a stale disposer cannot orphan the live listener", () => {
  it("keeps the table installed when a replaced installation's disposer is called again", () => {
    const { table, target, runCount } = buildTable();

    const firstDisposer = table.install(target);
    firstDisposer();
    table.install(target);

    // A replaced installation's disposer owns nothing and must not report the table uninstalled.
    firstDisposer();

    expect(table.installed).toBe(true);
    expect(() => table.install(target)).toThrow(/already installed/);

    pressChord(target);
    expect(runCount()).toBe(1);
  });
});

describe("KeybindingTable — the sessions list's key inside the terminal off macOS", () => {
  it("answers Ctrl+Alt+Shift+B in the terminal and leaves plain Ctrl+Alt+B to the program", () => {
    // Mutation: treating the terminal as text entry drops the list's key there; matching the
    // chord as written takes plain Ctrl+Alt+B from the program. The chord is the list's off macOS,
    // written here rather than read from the rail, whose `$mod` resolves by the host running this.
    let toggles = 0;
    const registry = new CommandRegistry();
    registry.register({
      id: "frame.toggleSessionsList",
      title: "Sessions list",
      group: "Sessions",
      run: () => {
        toggles += 1;
      },
    });
    const table = new KeybindingTable({
      registry,
      readContext: () => ({}),
      convention: LINUX_KEYBOARD_CONVENTION,
    });
    // Written with Control rather than `$mod`, which tinykeys resolves by the host running the test.
    table.setBindings([{ chord: "Control+Alt+KeyB", commandId: "frame.toggleSessionsList" }]);
    const terminal = document.createElement("div");
    terminal.className = "xterm";
    const terminalInput = document.createElement("textarea");
    terminal.append(terminalInput);
    document.body.append(terminal);
    const stopTable = table.install(terminal);

    const pressB = (shiftKey: boolean): KeyboardEvent => {
      const press = shortcutKeydown({
        key: shiftKey ? "B" : "b",
        code: "KeyB",
        ctrlKey: true,
        altKey: true,
        shiftKey,
        bubbles: true,
        cancelable: true,
      });
      terminalInput.dispatchEvent(press);
      return press;
    };
    const plain = pressB(false);
    const shifted = pressB(true);
    stopTable();
    terminal.remove();

    expect(plain.defaultPrevented).toBe(false);
    expect(shifted.defaultPrevented).toBe(true);
    expect(toggles).toBe(1);
  });
});
