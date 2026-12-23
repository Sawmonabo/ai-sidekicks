// The composer's commands: the palette row that asks for the composer, and the one that moves what
// the lead waits on to the background.
//
// Each asks rather than acts: the composer owns its input element and follows its session's
// running commands and helpers, so it decides what the ask means. There is deliberately no `when`
// clause: whether a composer is mounted is already answered by a listener existing, and an ask
// nobody listens for is dropped.

import { PublishedValue } from "#renderer/lib/published-value.js";
import { WHEN_SESSION_ACTIVE } from "#renderer/registries/commands/when-clause/vocabulary.js";
import type { CommandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { SESSIONS_COMMAND_GROUP } from "#renderer/registries/commands/groups.js";
import { requestMoveToBackground } from "../background-requests.js";
import { requestComposerFocus } from "../focus-requests.js";

/**
 * Id of the focus-composer command, shared by the command and its keybinding. A binding
 * names a command by id and nothing checks it resolves, so both read this one constant.
 */
export const COMPOSER_FOCUS_COMMAND_ID = "frame.focusComposer";

/** Id of the move-to-background command, shared by the command and its keybinding. */
export const MOVE_TO_BACKGROUND_COMMAND_ID = "composer.moveToBackground";

/** Interrupt the lead, the sessions exchanging messages with it and all its children. */
export const INTERRUPT_EVERYTHING_COMMAND_ID = "composer.interruptEverything";

/** The current session publishes one handler shared by the chord, palette and working line. */
export const interruptEverything: PublishedValue<() => Promise<void>> = new PublishedValue();

const INTERRUPT_EVERYTHING_COMMAND: CommandDefinition = {
  id: INTERRUPT_EVERYTHING_COMMAND_ID,
  title: "Interrupt everything",
  group: SESSIONS_COMMAND_GROUP,
  description:
    "Interrupts the lead and stops every sidekick, when nothing is selected and the focus " +
    "is outside the terminal.",
  actPhrase: "interrupts everything",
  when: WHEN_SESSION_ACTIVE,
  get isUnavailable() {
    return interruptEverything.current === undefined;
  },
  run: () => interruptEverything.current?.(),
};

/** The palette category the composer's own commands sit under. */
export const COMPOSE_COMMAND_GROUP = "Compose";

const COMPOSER_COMMAND_OWNER = "composer-commands";

const FOCUS_COMPOSER_COMMAND: CommandDefinition = {
  id: COMPOSER_FOCUS_COMMAND_ID,
  title: "Focus message box",
  group: COMPOSE_COMMAND_GROUP,
  description: "Puts the caret in the message box.",
  actPhrase: "puts the caret in the message box",
  keywords: ["message", "type", "prompt", "input"],
  run: () => {
    requestComposerFocus();
  },
};

const MOVE_TO_BACKGROUND_COMMAND: CommandDefinition = {
  id: MOVE_TO_BACKGROUND_COMMAND_ID,
  title: "Move to background",
  group: SESSIONS_COMMAND_GROUP,
  description: "Moves the running command or sidekick to the background, in a Claude Code session.",
  actPhrase: "moves to the background",
  keywords: ["command", "helper", "background", "running"],
  run: () => {
    requestMoveToBackground();
  },
};

/** Contribute the composer's commands to a window's registry (a parameter, so tests own theirs). */
export function registerComposerCommands(registry: CommandContributionRegistry): void {
  registry.contribute({
    owner: COMPOSER_COMMAND_OWNER,
    commands: [FOCUS_COMPOSER_COMMAND, MOVE_TO_BACKGROUND_COMMAND, INTERRUPT_EVERYTHING_COMMAND],
    keyBindings: [],
  });
}
