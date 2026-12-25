import type { Keybinding } from "../commands/keybinding.js";
import { PANE_LAYOUT_COMMAND_GROUP, SESSIONS_COMMAND_GROUP } from "../commands/groups.js";
import { WHEN_FIND_FOCUSED } from "../commands/when-clause/vocabulary.js";
import { COMMAND_PALETTE_OPEN_CHORD } from "#renderer/lib/chord/command-palette.js";

type LocalKeybinding = Keybinding & Required<Pick<Keybinding, "local">>;

/** A single configurable local binding serves the active lead or child interrupt. */
export const INTERRUPT_BINDING_ID = "composer.interrupt";

/** Keys handled by the focused control or window itself, outside the palette's command list. */
export const LOCAL_KEYBINDINGS: readonly LocalKeybinding[] = [
  {
    commandId: "app.palette",
    chord: COMMAND_PALETTE_OPEN_CHORD,
    allowInTextInput: true,
    local: {
      title: "Command palette",
      group: "App",
      description: "Opens or closes the command palette.",
    },
  },
  {
    commandId: "app.cycleAccounts",
    chord: "$mod+Alt+KeyA",
    allowInTextInput: true,
    local: {
      title: "Cycle accounts",
      group: "App",
      hold: true,
      description:
        "Moves the Default mark through a provider's saved accounts while the key is held, " +
        "and settles on the one under the mark when it is released.",
    },
  },
  {
    commandId: "composer.send",
    chord: "Enter",
    when: `!${WHEN_FIND_FOCUSED}`,
    answersInTerminal: false,
    local: {
      title: "Send message",
      group: SESSIONS_COMMAND_GROUP,
      description: "Sends the message in the open session.",
    },
  },
  {
    commandId: "composer.searchSent",
    chord: "Control+r",
    answersInTerminal: false,
    local: {
      title: "Search sent messages",
      group: SESSIONS_COMMAND_GROUP,
      description: "Searches the messages sent in the open session, from the message box.",
    },
  },
  {
    commandId: INTERRUPT_BINDING_ID,
    chord: "Escape",
    when: `!${WHEN_FIND_FOCUSED}`,
    answersInTerminal: false,
    local: {
      title: "Interrupt",
      group: SESSIONS_COMMAND_GROUP,
      description: "Interrupts the sidekick in view when nothing on the screen is open to close.",
    },
  },
  {
    commandId: "review.nextFile",
    chord: "j",
    answersInTerminal: false,
    local: {
      title: "Next file",
      group: PANE_LAYOUT_COMMAND_GROUP,
      description: "Moves to the next file in Review.",
    },
  },
  {
    commandId: "review.previousFile",
    chord: "k",
    answersInTerminal: false,
    local: {
      title: "Previous file",
      group: PANE_LAYOUT_COMMAND_GROUP,
      description: "Moves to the previous file in Review.",
    },
  },
];
