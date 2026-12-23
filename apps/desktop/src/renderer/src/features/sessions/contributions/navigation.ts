import { Emitter } from "#renderer/lib/emitter.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/lib/chord/convention/selection.js";
import { readCommandWindow } from "#renderer/registries/commands/command-window.js";
import type { CommandContribution } from "#renderer/registries/commands/contributions.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { SESSIONS_COMMAND_GROUP } from "#renderer/registries/commands/groups.js";
import type { Keybinding } from "#renderer/registries/commands/keybinding.js";

type Navigation =
  | { readonly kind: "search" }
  | { readonly kind: "step"; readonly step: 1 | -1 }
  | { readonly kind: "open"; readonly index: number };

interface NavigationCommand
  extends
    Required<Pick<CommandDefinition, "id" | "title" | "description">>,
    Pick<Keybinding, "chord"> {
  readonly request: Navigation;
}

/** One window takes each request, even while the sessions list is closed. */
export const sessionNavigation: Emitter<{
  readonly document: Document;
  readonly request: Navigation;
}> = new Emitter("navigate sessions");

/** Numbered keys follow the order drawn by the list. */
export const SESSION_POSITIONS: readonly NavigationCommand[] = Array.from(
  { length: 9 },
  (_, index): NavigationCommand => ({
    id: `session.open${String(index + 1)}`,
    chord: `$mod+Digit${String(index + 1)}`,
    title: `Open session ${String(index + 1)}`,
    description: `Opens session ${String(index + 1)} in the sessions list.`,
    request: { kind: "open", index },
  }),
);

/** The list's field shows this command's effective shortcut, including a custom binding. */
export const SESSION_LIST_SEARCH_ID = "session.searchList";

const mac = HOST_KEYBOARD_CONVENTION.applicationModifier === "Meta";
const navigation: readonly NavigationCommand[] = [
  {
    id: SESSION_LIST_SEARCH_ID,
    title: "Search sessions",
    description: "Opens the sessions list and focuses its search box.",
    chord: "$mod+k",
    request: { kind: "search" },
  },
  {
    id: "session.next",
    title: "Next session",
    description: "Switches to the next session in the list.",
    chord: mac ? "$mod+Alt+ArrowDown" : "$mod+Shift+BracketRight",
    request: { kind: "step", step: 1 },
  },
  {
    id: "session.previous",
    title: "Previous session",
    description: "Switches to the previous session in the list.",
    chord: mac ? "$mod+Alt+ArrowUp" : "$mod+Shift+BracketLeft",
    request: { kind: "step", step: -1 },
  },
  ...SESSION_POSITIONS,
];

/** The shortcuts and their palette rows use the same request in the window that took the press. */
export const SESSION_NAVIGATION_COMMANDS: CommandContribution = {
  owner: "session.navigation",
  commands: navigation.map(({ id, title, description, request }) => ({
    id,
    title,
    description,
    group: SESSIONS_COMMAND_GROUP,
    run: () => {
      const document = readCommandWindow();
      if (document) sessionNavigation.emit({ document, request });
    },
  })),
  keyBindings: navigation.map(({ id, chord }) => ({
    commandId: id,
    chord,
    allowInTextInput: true,
  })),
};
