// The palette keeps the label, commands and folder that were offered together at open.

import {
  followCommandWindow,
  readCommandWindow,
} from "#renderer/registries/commands/command-window.js";
import { withPaletteSource } from "#renderer/registries/commands/terminal.js";
import type { CommandDefinition, CommandFolder } from "#renderer/registries/commands/definition.js";
import type { CommandSearchResult } from "#renderer/registries/commands/ranking.js";
import { captureCommandResult } from "#renderer/registries/commands/refusal.js";
import type { CommandRegistry } from "#renderer/registries/commands/registry.js";
import type { WhenClauseContext } from "#renderer/registries/commands/when-clause/semantics.js";

/** One opening's commands and the context their chords and actions use. */
export interface LatchedPaletteScope {
  readonly scopeLabel: string | undefined;
  readonly context: WhenClauseContext;
  readonly subscribe: (listener: () => void) => () => void;
  readonly search: (query: string) => readonly CommandSearchResult[];
  readonly run: (result: CommandSearchResult) => void;
}

/** A withdrawn command cannot run, even if a new command has since claimed the same id. */
export function capturePaletteScope(
  registry: CommandRegistry,
  context: WhenClauseContext,
  scopeLabel: string | undefined,
  folder: CommandFolder | undefined,
): LatchedPaletteScope {
  const owner = readCommandWindow();
  const source = owner?.activeElement ?? null;
  const commands = registry.commandsFor(context);
  const search = registry.paletteSearch(commands);
  const targets = new Map<NonNullable<CommandDefinition["target"]>, string | undefined>();
  for (const { target } of commands) {
    if (target !== undefined) targets.set(target, target.id);
  }
  const stillHere = ({ target }: CommandDefinition): boolean =>
    target === undefined || (owner === readCommandWindow() && targets.get(target) === target.id);
  return {
    scopeLabel,
    context,
    subscribe: (listener) => {
      const stops = Array.from(targets.keys(), (target) => target.subscribe(listener));
      const stopFollowing = targets.size ? followCommandWindow(listener) : undefined;
      return () => {
        stopFollowing?.();
        for (const stop of stops) stop();
      };
    },
    search: (query) => search(query).filter(({ command }) => stillHere(command)),
    run: ({ command }) => {
      if (registry.get(command.id) !== command || !stillHere(command)) {
        return;
      }
      const report = captureCommandResult();
      const outcome = withPaletteSource(source, () => registry.invoke(command.id, context, folder));
      if (outcome.status === "ran") {
        report(outcome.command, outcome.completion, folder);
      }
    },
  };
}
