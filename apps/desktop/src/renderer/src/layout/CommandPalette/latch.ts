// The palette keeps the label, commands and folder that were offered together at open.

import { readCommandWindow } from "#renderer/registries/commands/command-window.js";
import { withPaletteSource } from "#renderer/registries/commands/terminal.js";
import type { CommandFolder } from "#renderer/registries/commands/definition.js";
import type { CommandSearchResult } from "#renderer/registries/commands/ranking.js";
import { reportCommandFailure } from "#renderer/registries/commands/refusal.js";
import type { CommandRegistry } from "#renderer/registries/commands/registry.js";
import type { WhenClauseContext } from "#renderer/registries/commands/when-clause/semantics.js";

/** One opening's commands and the context their chords and actions use. */
export interface LatchedPaletteScope {
  readonly scopeLabel: string | undefined;
  readonly context: WhenClauseContext;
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
  const source = readCommandWindow()?.activeElement ?? null;
  return {
    scopeLabel,
    context,
    search: registry.paletteSearch(context),
    run: ({ command }) => {
      if (registry.get(command.id) !== command) {
        return;
      }
      const outcome = withPaletteSource(source, () => registry.invoke(command.id, context, folder));
      if (outcome.status === "ran") {
        reportCommandFailure(outcome.command, outcome.completion);
      }
    },
  };
}
