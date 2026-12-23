// The pane layout's palette rows, the four moves' chords and the inspector's. Each row is
// contributed once at composition time and resolves the newest mounted pane layout
// (`MountedPaneLayouts`) when it is pressed. A layout that closed takes no press.
//
// The moves are chords in the window's table, live only with focus in a pane, and the inspector's
// is live anywhere in a session: the table skips a press in a text field, so there the keys reach
// the field, and inside the terminal the table answers only the key it derives for a chord (⌘
// chords on macOS, Ctrl+Shift elsewhere); every other press reaches the shell. Focusing and
// closing stay on the block's own element behind the wider `isEditableTarget`
// (`lib/editable-target.ts`), since a listbox in a pane takes bare arrows.

import { readCommandWindow } from "#renderer/registries/commands/command-window.js";
import { type CommandDefinition } from "#renderer/registries/commands/definition.js";
import { type CommandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import { PANE_LAYOUT_COMMAND_GROUP } from "#renderer/registries/commands/groups.js";
import { type Keybinding } from "#renderer/registries/commands/keybinding.js";
import { WHEN_SESSION_ACTIVE } from "#renderer/registries/commands/when-clause/vocabulary.js";
import type { PaneLayoutActName, PaneLayoutActs } from "../pane-layout/acts.js";
import { mountedPaneLayouts, type MountedPaneLayouts } from "../pane-layout/mounted.js";

/**
 * The owner string this contribution carries. The command registry is owner-scoped, so
 * composing twice (a hot reload, a second test) replaces these rows instead of raising.
 */
export const PANE_LAYOUT_COMMAND_OWNER = "pane-layout";

/** The ids of the four move commands, each bound to an `Alt+Shift` arrow. */
const PANE_MOVE_COMMAND_IDS = {
  movePaneLeft: "paneLayout.movePaneLeft",
  movePaneRight: "paneLayout.movePaneRight",
  moveTerminalUp: "paneLayout.moveTerminalUp",
  moveTerminalDown: "paneLayout.moveTerminalDown",
} as const;

/** The clause the four move chords are live under: focus in one of the session's panes. */
const WHEN_PANE_FOCUSED = "sessionActive && paneFocused";

/** The session header's pane commands. */
const TOGGLE_REVIEW_COMMAND_ID = "paneLayout.toggleReview";
const OPEN_PREVIEW_COMMAND_ID = "paneLayout.openPreview";
const OPEN_INSPECTOR_COMMAND_ID = "paneLayout.openInspector";

/** Default shortcut printed beside the inspector in the session menu. */
export const OPEN_INSPECTOR_CHORD = "$mod+i";

/** The four move chords and the inspector's. */
const PANE_LAYOUT_KEY_BINDINGS: readonly Keybinding[] = [
  {
    chord: "Alt+Shift+ArrowLeft",
    commandId: PANE_MOVE_COMMAND_IDS.movePaneLeft,
    when: WHEN_PANE_FOCUSED,
  },
  {
    chord: "Alt+Shift+ArrowRight",
    commandId: PANE_MOVE_COMMAND_IDS.movePaneRight,
    when: WHEN_PANE_FOCUSED,
  },
  {
    chord: "Alt+Shift+ArrowUp",
    commandId: PANE_MOVE_COMMAND_IDS.moveTerminalUp,
    when: WHEN_PANE_FOCUSED,
  },
  {
    chord: "Alt+Shift+ArrowDown",
    commandId: PANE_MOVE_COMMAND_IDS.moveTerminalDown,
    when: WHEN_PANE_FOCUSED,
  },
  { chord: "$mod+Shift+g", commandId: TOGGLE_REVIEW_COMMAND_ID, when: WHEN_SESSION_ACTIVE },
  { chord: "$mod+Shift+b", commandId: OPEN_PREVIEW_COMMAND_ID, when: WHEN_SESSION_ACTIVE },
  { chord: OPEN_INSPECTOR_CHORD, commandId: OPEN_INSPECTOR_COMMAND_ID, when: WHEN_SESSION_ACTIVE },
];

/** Build the palette commands, given the acts each one performs. */
export function paneLayoutPaletteCommands(acts: PaneLayoutActs): readonly CommandDefinition[] {
  return [
    {
      id: "paneLayout.focusNextPane",
      title: "Focus the next pane",
      group: PANE_LAYOUT_COMMAND_GROUP,
      when: WHEN_SESSION_ACTIVE,
      keywords: ["pane", "cycle", "right", "forward"],
      run: acts.focusNextPane,
    },
    {
      id: "paneLayout.focusPreviousPane",
      title: "Focus the previous pane",
      group: PANE_LAYOUT_COMMAND_GROUP,
      when: WHEN_SESSION_ACTIVE,
      keywords: ["pane", "cycle", "left", "back"],
      run: acts.focusPreviousPane,
    },
    {
      id: "paneLayout.closePane",
      title: "Close the focused pane",
      group: PANE_LAYOUT_COMMAND_GROUP,
      when: WHEN_SESSION_ACTIVE,
      keywords: ["pane", "dismiss", "hide"],
      run: acts.closeFocusedPane,
    },
    {
      id: PANE_MOVE_COMMAND_IDS.movePaneLeft,
      title: "Move pane left",
      group: PANE_LAYOUT_COMMAND_GROUP,
      description:
        "Moves the focused pane one place to the left, and past the end to the other side of the conversation.",
      when: WHEN_SESSION_ACTIVE,
      keywords: ["pane", "reorder", "rearrange", "side"],
      run: acts.moveFocusedPaneLeft,
    },
    {
      id: PANE_MOVE_COMMAND_IDS.movePaneRight,
      title: "Move pane right",
      group: PANE_LAYOUT_COMMAND_GROUP,
      description:
        "Moves the focused pane one place to the right, and past the end to the other side of the conversation.",
      when: WHEN_SESSION_ACTIVE,
      keywords: ["pane", "reorder", "rearrange", "side"],
      run: acts.moveFocusedPaneRight,
    },
    {
      id: PANE_MOVE_COMMAND_IDS.moveTerminalUp,
      title: "Move terminal up",
      group: PANE_LAYOUT_COMMAND_GROUP,
      description: "Puts the terminal above the panes.",
      when: WHEN_SESSION_ACTIVE,
      keywords: ["terminal", "shell", "above"],
      run: acts.moveTerminalUp,
    },
    {
      id: PANE_MOVE_COMMAND_IDS.moveTerminalDown,
      title: "Move terminal down",
      group: PANE_LAYOUT_COMMAND_GROUP,
      description: "Puts the terminal below the panes.",
      when: WHEN_SESSION_ACTIVE,
      keywords: ["terminal", "shell", "below"],
      run: acts.moveTerminalDown,
    },
    {
      id: TOGGLE_REVIEW_COMMAND_ID,
      title: "Review",
      description: "Shows or hides the review pane beside the transcript.",
      group: PANE_LAYOUT_COMMAND_GROUP,
      when: WHEN_SESSION_ACTIVE,
      keywords: ["pane", "diff", "git", "changes"],
      run: acts.toggleReview,
    },
    {
      id: OPEN_PREVIEW_COMMAND_ID,
      title: "Preview",
      name: "Open Preview",
      group: PANE_LAYOUT_COMMAND_GROUP,
      when: WHEN_SESSION_ACTIVE,
      keywords: ["pane", "browser", "dev server"],
      run: acts.openPreview,
    },
    {
      id: OPEN_INSPECTOR_COMMAND_ID,
      title: "Inspector",
      name: "Open inspector",
      group: PANE_LAYOUT_COMMAND_GROUP,
      when: WHEN_SESSION_ACTIVE,
      keywords: ["pane", "workspace", "details", "facts"],
      run: acts.openInspector,
    },
  ];
}

/**
 * Contribute the pane layout's commands to a window. Takes the registry rather than the
 * module-scope one, so a test contributes into one it owns.
 */
export function registerPaneLayoutCommands(
  registry: CommandContributionRegistry,
  mountedLayouts: MountedPaneLayouts = mountedPaneLayouts,
): void {
  registry.contribute({
    owner: PANE_LAYOUT_COMMAND_OWNER,
    commands: paneLayoutPaletteCommands(actsOnTheMountedPaneLayout(mountedLayouts)),
    keyBindings: PANE_LAYOUT_KEY_BINDINGS,
  });
}

/**
 * The act set every contributed command runs through. Written out rather than derived from a
 * name list, so an act added to `PaneLayoutActs` fails to compile here.
 */
function actsOnTheMountedPaneLayout(mountedLayouts: MountedPaneLayouts): PaneLayoutActs {
  const perform = (act: PaneLayoutActName): void => {
    mountedLayouts.perform(act, readCommandWindow());
  };
  return {
    focusNextPane: () => {
      perform("focusNextPane");
    },
    focusPreviousPane: () => {
      perform("focusPreviousPane");
    },
    closeFocusedPane: () => {
      perform("closeFocusedPane");
    },
    moveFocusedPaneLeft: () => {
      perform("moveFocusedPaneLeft");
    },
    moveFocusedPaneRight: () => {
      perform("moveFocusedPaneRight");
    },
    moveTerminalUp: () => {
      perform("moveTerminalUp");
    },
    moveTerminalDown: () => {
      perform("moveTerminalDown");
    },
    toggleReview: () => {
      perform("toggleReview");
    },
    openPreview: () => {
      perform("openPreview");
    },
    openInspector: () => {
      perform("openInspector");
    },
  };
}
