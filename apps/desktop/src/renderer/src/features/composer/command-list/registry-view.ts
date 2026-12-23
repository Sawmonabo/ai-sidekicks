// The composer's view of the console's command registry: what it may offer and what it may run.
// It reads the window-scoped registry the palette reads, so `/name` and the palette agree. The
// `when` context is typed `WindowWhenClauseContext`: a clause naming a key the context lacks
// evaluates false, so a hand-written context would silently hide commands.

import { type WindowWhenClauseContext } from "#renderer/registries/commands/when-clause/vocabulary.js";
import { readCommandWindow } from "#renderer/registries/commands/command-window.js";
import { commandRegistry } from "#renderer/registries/commands/registry.js";
import { type CommandInvocationOutcome } from "#renderer/registries/commands/registry.js";
import { type CommandDefinition } from "#renderer/registries/commands/definition.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import { CONSOLE_WORDS } from "./console/words.js";
import type { ComposerCommandLineHandlers } from "./line-handlers.js";
import { readCanMoveToBackground } from "../background-requests.js";
import { visibleBadges } from "../strip/badge.js";

/**
 * The narrow face of the console's command list the composer reads and acts through. Only what
 * runs here is listed and recognized: a command hidden or closed here is neither drawn in the
 * popover nor run when typed, and is sent as typed instead.
 */
export interface ComposerCommands {
  /** Every command offered where this composer is and not closed, ordered by group then title. */
  readonly runnableCommands: readonly Pick<CommandDefinition, "id" | "title" | "name">[];
  /** The ids of `runnableCommands`, which a typed name is recognized against. */
  readonly runnableCommandIds: readonly string[];
  /** Run one by id, fail-closed on visibility. Never awaits the command itself. */
  invoke(commandId: string): CommandInvocationOutcome;
}

/**
 * Read the console's commands as this composer's route sees them. Built per call, not memoized:
 * the frame registers commands after a child mounts, so a list captured at mount would stay empty.
 */
export function readComposerCommands(
  route: AppRoute,
  handlers?: ComposerCommandLineHandlers,
): ComposerCommands {
  const whenContext = composerWhenContext(route);
  const registered = commandRegistry.commandsFor(whenContext);
  const runnableCommands = [
    ...CONSOLE_WORDS.filter(([id]) => id !== "daybreak" || handlers?.has(id) === true).map(
      ([id, title]) => ({ id, title }),
    ),
    ...Array.from(handlers?.keys() ?? [])
      .filter((id) => !CONSOLE_WORDS.some(([word]) => word === id))
      .map((id) => ({ id, title: "/" + id })),
    ...registered,
  ];
  return {
    runnableCommands,
    runnableCommandIds: runnableCommands.map((command) => command.id),
    invoke: (commandId: string) => commandRegistry.invoke(commandId, whenContext),
  };
}

// A draft has no session to act on. The composer sits outside the focused pane.
function composerWhenContext(route: AppRoute): WindowWhenClauseContext {
  return {
    sessionActive: route.kind === "session",
    onSessions: false,
    onSession: route.kind === "session",
    onWorkflows: false,
    onSettings: false,
    transcriptHoldsRunGroup: false,
    paneFocused: false,
    previewFocused: false,
    commandCanMoveToBackground: readCanMoveToBackground(),
    sidekicksBadgeVisible:
      route.kind === "session" && visibleBadges.isVisible(readCommandWindow(), route.sessionId),
    canInitializeGit: false,
  };
}
