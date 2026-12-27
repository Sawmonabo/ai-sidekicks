// The composer's keybindings: the chord that asks for the composer from anywhere in the window, and
// the one that moves what the lead waits on to the background, Ctrl+B unless rebound.

import type { CommandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import type { Keybinding } from "#renderer/registries/commands/keybinding.js";
import {
  COMPOSER_FOCUS_COMMAND_ID,
  MOVE_TO_BACKGROUND_COMMAND_ID,
  INTERRUPT_EVERYTHING_COMMAND_ID,
  WHEN_MOVE_TO_BACKGROUND,
} from "./commands.js";

/** The shipped key for focusing the message box. */
export const COMPOSER_FOCUS_CHORD = "$mod+l";

/**
 * The composer chord's binding. `allowInTextInput` because the chord exists to move the caret
 * out of text inputs such as a find field.
 */
export const COMPOSER_FOCUS_KEYBINDING: Keybinding = {
  chord: COMPOSER_FOCUS_CHORD,
  commandId: COMPOSER_FOCUS_COMMAND_ID,
  allowInTextInput: true,
};

/**
 * Ctrl+B by default, the key the provider's own terminal moves a command or a helper with, written
 * as Control so it is never the platform's command key; a rebinding on Settings › Keyboard replaces
 * it. Bound only while a running command or a foreground helper can move, and live in the message
 * line, where it is pressed while a turn runs; otherwise the press stays the line's own. It has no
 * key inside the terminal, where the press is the program's.
 */
const MOVE_TO_BACKGROUND_KEYBINDING: Keybinding = {
  chord: "Control+b",
  commandId: MOVE_TO_BACKGROUND_COMMAND_ID,
  when: WHEN_MOVE_TO_BACKGROUND,
  allowInTextInput: true,
  answersInTerminal: false,
};

const INTERRUPT_EVERYTHING_KEYBINDING: Keybinding = {
  chord: "Control+c",
  commandId: INTERRUPT_EVERYTHING_COMMAND_ID,
  when: "sessionActive",
  allowInTextInput: true,
  answersInTerminal: false,
  yieldsToCopy: true,
  yieldsToOverlay: true,
};

const COMPOSER_KEYBINDING_OWNER = "composer-keybindings";

/** Contribute the composer's keybindings to the supplied registry, so tests own theirs. */
export function registerComposerKeybindings(registry: CommandContributionRegistry): void {
  registry.contribute({
    owner: COMPOSER_KEYBINDING_OWNER,
    commands: [],
    keyBindings: [
      COMPOSER_FOCUS_KEYBINDING,
      MOVE_TO_BACKGROUND_KEYBINDING,
      INTERRUPT_EVERYTHING_KEYBINDING,
    ],
  });
}
