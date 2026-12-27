// Focus and background commands ask the composer that owns its input and active work.
// Interrupt everything also identifies the session and turn offered in the active window.

import { Emitter } from "#renderer/lib/emitter.js";
import { readCommandWindow } from "#renderer/registries/commands/command-window.js";
import { WHEN_SESSION_ACTIVE } from "#renderer/registries/commands/when-clause/vocabulary.js";
import type { CommandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { SESSIONS_COMMAND_GROUP } from "#renderer/registries/commands/groups.js";
import { readCanMoveToBackground, requestMoveToBackground } from "../background-requests.js";
import { requestComposerFocus } from "../focus-requests.js";

/**
 * Id of the focus-composer command, shared by the command and its keybinding. A binding
 * names a command by id and nothing checks it resolves, so both read this one constant.
 */
export const COMPOSER_FOCUS_COMMAND_ID = "frame.focusComposer";

/** Id of the move-to-background command, shared by the command and its keybinding. */
export const MOVE_TO_BACKGROUND_COMMAND_ID = "composer.moveToBackground";

/** The palette and the keyboard share the current session's foreground target. */
export const WHEN_MOVE_TO_BACKGROUND = "sessionActive && commandCanMoveToBackground";

/** Interrupt the lead, the sessions exchanging messages with it and all its children. */
export const INTERRUPT_EVERYTHING_COMMAND_ID = "composer.interruptEverything";

interface InterruptTarget {
  readonly id: string;
  readonly stop: () => Promise<void>;
}

const targets = new WeakMap<Document, InterruptTarget>();
const changes = new Emitter<void>("Interrupt everything target");

/** One focused session per window. Only its own publisher can withdraw it. */
export function publishInterruptEverything(owner: Document, target: InterruptTarget): () => void {
  targets.set(owner, target);
  changes.emit();
  return () => {
    if (targets.get(owner) === target) {
      targets.delete(owner);
      changes.emit();
    }
  };
}

function activeTarget(): InterruptTarget | undefined {
  const owner = readCommandWindow();
  return owner && targets.get(owner);
}

const INTERRUPT_EVERYTHING_COMMAND: CommandDefinition = {
  id: INTERRUPT_EVERYTHING_COMMAND_ID,
  title: "Interrupt everything",
  group: SESSIONS_COMMAND_GROUP,
  description:
    "Interrupts the lead, the sessions exchanging messages with it and every sidekick. " +
    "With text selected the shortcut copies it, and the terminal keeps its own shortcuts.",
  actPhrase: "interrupts everything",
  when: WHEN_SESSION_ACTIVE,
  target: {
    get id() {
      return activeTarget()?.id;
    },
    subscribe: (listener) => changes.subscribe(listener),
  },
  get isUnavailable() {
    return activeTarget() === undefined;
  },
  run: () => activeTarget()?.stop(),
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
  description: "Moves the running command or sidekick to the background.",
  when: WHEN_MOVE_TO_BACKGROUND,
  get isUnavailable() {
    return !readCanMoveToBackground();
  },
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
