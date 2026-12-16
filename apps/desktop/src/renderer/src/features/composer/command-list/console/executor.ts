// Wait for a recognized command before clearing the line. A failure reaches the dispatching
// window's toast and leaves the words in place. The provider receives an unrecognized line.

import { stateCommandFailure } from "#renderer/registries/commands/refusal.js";
import type { CommandExecutor, CommandOutcome, ComposerCommandLine } from "../../types.js";
import { CONSOLE_COMMAND_REFUSAL_ORIGIN } from "./recognizer.js";
import { type ComposerCommands } from "../registry-view.js";
import { type ComposerCommandLineHandlers } from "../line-handlers.js";

/**
 * Build the executor for one composer. Commands and handlers are read through thunks: the
 * frame registers this window's commands after the composer mounts, and the handlers close
 * over the composer's address, which moves.
 */
export function createConsoleCommandExecutor(options: {
  readonly readCommands: () => ComposerCommands;
  readonly readCommandLineHandlers: () => ComposerCommandLineHandlers;
  /**
   * Commands that read their arguments off the typed line. One with no handler settles as
   * `not-run`; the argument-free registry act would report `applied` for a dropped line.
   */
  readonly lineReadingCommandIds: readonly string[];
}): CommandExecutor {
  return async (line: ComposerCommandLine): Promise<CommandOutcome> => {
    const commands = options.readCommands();
    const command = commands.runnableCommands.find(
      (candidate) => candidate.id === line.commandName,
    );
    if (command === undefined) {
      // The registry changed since the router claimed the name or the list was drawn.
      return { status: "send-as-typed" };
    }
    const reportFailure = stateCommandFailure(CONSOLE_COMMAND_REFUSAL_ORIGIN, command);
    try {
      // Argument-reading commands need the typed line. Running their palette act would drop it.
      const handler = options.readCommandLineHandlers().get(command.id);
      if (handler !== undefined) {
        return await handler(line);
      }
      if (options.lineReadingCommandIds.includes(command.id)) {
        return { status: "not-run" };
      }
      const outcome = commands.invoke(command.id);
      if (outcome.status !== "ran") {
        return { status: "send-as-typed" };
      }
      await outcome.completion;
      return { status: "applied" };
    } catch (failure) {
      reportFailure(failure);
      return { status: "not-run" };
    }
  };
}
