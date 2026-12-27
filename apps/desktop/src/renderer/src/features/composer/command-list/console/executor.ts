// Wait for a recognized command before clearing the line. A refusal stays beside the typed
// words. The provider receives an unrecognized line.

import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { commandFailure } from "#renderer/registries/commands/refusal.js";
import { selectsLead } from "./lead.js";
import type { CommandExecutor, CommandOutcome, ComposerCommandLine } from "../../types.js";
import { CONSOLE_COMMAND_REFUSAL_ORIGIN } from "./recognizer.js";
import { readComposerCommands, type ComposerCommands } from "../registry-view.js";
import {
  composerLineHandlers,
  LINE_READING_COMMAND_IDS,
  type ComposerCommandLineHandlers,
} from "../line-handlers.js";
import { compactCommandDefinition } from "../compaction.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { WORKFLOW_COMMAND_ROOT, WORKFLOW_COMMAND_TITLE } from "../workflow/grammar.js";
import { workflowStartOperationsOver } from "../workflow/start-from-line.js";
import { sessionActions } from "./session.js";
import { consoleWord } from "./words.js";
import { readSlashCommandName, splitFirstWord } from "../../slash-command-syntax.js";

/**
 * Build the executor for one composer. Commands and handlers are read through thunks: the
 * frame registers this window's commands after the composer mounts, and the handlers close
 * over the composer's address, which moves.
 */
export function createConsoleCommandExecutor(options: {
  readonly readProvider?: () => ProviderSection | undefined;
  readonly readCommands: () => {
    readonly runnableCommands: readonly Pick<CommandDefinition, "id" | "title" | "name">[];
    readonly invoke: ComposerCommands["invoke"];
  };
  readonly readCommandLineHandlers: () => ComposerCommandLineHandlers;
  /**
   * Commands that read their arguments off the typed line. One with no handler settles as
   * `not-run`; the argument-free registry act would report `applied` for a dropped line.
   */
  readonly lineReadingCommandIds: readonly string[];
}): CommandExecutor {
  return async (line: ComposerCommandLine): Promise<CommandOutcome> => {
    const commands = options.readCommands();
    const name = consoleWord(line.commandName, options.readProvider?.()) ?? line.commandName;
    const command = commands.runnableCommands.find((candidate) => candidate.id === name);
    if (command === undefined) {
      // The registry changed since the router claimed the name or the list was drawn.
      return name === "goal" || selectsLead(name)
        ? { status: "not-run" }
        : { status: "send-as-typed" };
    }
    const refused = (failure: unknown): CommandOutcome => ({
      status: "refused",
      refusal: commandFailure(CONSOLE_COMMAND_REFUSAL_ORIGIN, command, failure),
    });
    try {
      // Argument-reading commands need the typed line. Running their palette act would drop it.
      const handler = options.readCommandLineHandlers().get(command.id);
      if (handler !== undefined) {
        const result = await handler(line);
        return result.status === "refused" ? refused(result.refusal) : result;
      }
      if (
        command.id === "goal" ||
        selectsLead(command.id) ||
        options.lineReadingCommandIds.includes(command.id)
      ) {
        return { status: "not-run" };
      }
      if (splitFirstWord(line.text).rest.length !== 0) return { status: "send-as-typed" };
      const outcome = commands.invoke(command.id);
      if (outcome.status !== "ran") {
        return { status: "send-as-typed" };
      }
      await outcome.completion;
      return { status: "applied" };
    } catch (failure) {
      return refused(failure);
    }
  };
}

/** Run a first line with the new session's handlers even before its palette rows mount. */
export function firstLineCommand(
  bridge: PlatformBridge,
  sessionId: SessionId,
  text: string,
  lead: () => string | undefined,
  target: Pick<ComposerProps, "frameStore" | "sessionStore">,
  provider: ProviderSection | undefined,
): (() => Promise<CommandOutcome>) | undefined {
  const commandName = readSlashCommandName(text);
  if (commandName === undefined || commandName.length === 0) {
    return undefined;
  }
  const handlers = new Map(
    composerLineHandlers(
      { operations: workflowStartOperationsOver(bridge), sessionId, target: { ...target, bridge } },
      { bridge, sessionId },
    ),
  );
  const actions = sessionActions({ bridge, sessionId, lead, sessionStore: target.sessionStore });
  for (const [word, handler] of actions) handlers.set(word, handler);
  // A palette id typed before a session mounts is just text.
  if (!handlers.has(consoleWord(commandName, provider) ?? commandName)) return undefined;
  const execute = createConsoleCommandExecutor({
    readProvider: () => provider,
    readCommands: () => {
      const commands = readComposerCommands({ kind: "session", sessionId }, handlers);
      return {
        invoke: commands.invoke,
        runnableCommands: [
          compactCommandDefinition(bridge, sessionId),
          { id: WORKFLOW_COMMAND_ROOT, title: WORKFLOW_COMMAND_TITLE },
          ...commands.runnableCommands,
        ],
      };
    },
    readCommandLineHandlers: () => handlers,
    lineReadingCommandIds: LINE_READING_COMMAND_IDS,
  });
  return () => execute({ commandName, text: text.trim() });
}
