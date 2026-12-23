import { HOST_KEYBOARD_CONVENTION } from "#renderer/lib/chord/convention/selection.js";
import type { CommandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import { PANE_LAYOUT_COMMAND_GROUP } from "#renderer/registries/commands/groups.js";
import { terminalTargets, type TerminalScroll } from "#renderer/registries/commands/terminal.js";
import { WHEN_SESSION_ACTIVE } from "#renderer/registries/commands/when-clause/vocabulary.js";

const usesCommand = HOST_KEYBOARD_CONVENTION.applicationModifier === "Meta";
const modifier = usesCommand ? "$mod" : "$mod+Shift";

const SCROLLS: ReadonlyArray<{
  readonly act: keyof TerminalScroll;
  readonly title: string;
  readonly description: string;
  readonly chord: string;
}> = [
  {
    act: "pageUp",
    title: "Scroll terminal up",
    description: "Scrolls the terminal up one page.",
    chord: modifier + "+PageUp",
  },
  {
    act: "pageDown",
    title: "Scroll terminal down",
    description: "Scrolls the terminal down one page.",
    chord: modifier + "+PageDown",
  },
  {
    act: "toTop",
    title: "Scroll terminal to top",
    description: "Scrolls the terminal to the oldest line it keeps.",
    chord: modifier + "+Home",
  },
  {
    act: "toBottom",
    title: "Scroll terminal to bottom",
    description: "Scrolls the terminal to its newest line.",
    chord: modifier + "+End",
  },
  {
    act: "lineUp",
    title: "Scroll terminal up one line",
    description: "Scrolls the terminal up one line.",
    chord: usesCommand ? "Alt+$mod+PageUp" : "$mod+Shift+ArrowUp",
  },
  {
    act: "lineDown",
    title: "Scroll terminal down one line",
    description: "Scrolls the terminal down one line.",
    chord: usesCommand ? "Alt+$mod+PageDown" : "$mod+Shift+ArrowDown",
  },
];

/** History commands operate solely on the active view, even while its shell is read-only. */
export function registerTerminalCommands(registry: CommandContributionRegistry): void {
  const group = PANE_LAYOUT_COMMAND_GROUP;
  const when = WHEN_SESSION_ACTIVE;
  const scrolls = SCROLLS.map((scroll) => ({ ...scroll, id: "terminal.scroll." + scroll.act }));
  registry.contribute({
    owner: "terminal",
    commands: [
      ...scrolls.map(({ id, act, title, description }) => ({
        id,
        title,
        description,
        group,
        when,
        get isUnavailable() {
          return terminalTargets.current === undefined;
        },
        run: () => terminalTargets.current?.scroll[act](),
      })),
      {
        id: "terminal.clear",
        title: "Clear the terminal",
        group,
        when,
        takesChord: false,
        get isUnavailable() {
          return terminalTargets.current === undefined;
        },
        run: () => terminalTargets.current?.clear(),
      },
    ],
    keyBindings: scrolls.map(({ id, chord }) => ({ commandId: id, chord, when })),
  });
}
