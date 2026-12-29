// Wait for a recognized command before clearing the line. A refusal stays beside the typed
// words. The provider receives an unrecognized line.

import type { FirstSendDestination } from "@ai-sidekicks/contracts/run/queue";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { commandFailure } from "#renderer/registries/commands/refusal.js";
import type { CommandExecutor, CommandOutcome, ComposerCommandLine } from "../../types.js";
import {
  CONSOLE_COMMAND_REFUSAL_ORIGIN,
  commandScope,
  commandUnavailable,
  PROVIDER_ANSWER,
  resolveCommand,
  type CommandResolution,
} from "./recognizer.js";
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
import { applySpeedCommand } from "./lead.js";
import { readSlashCommandName, splitFirstWord } from "../../slash-command-syntax.js";

/**
 * Build the executor for one composer. Commands and handlers are read through thunks: the
 * frame registers this window's commands after the composer mounts, and the handlers close
 * over the composer's address, which moves.
 */
export function createConsoleCommandExecutor(options: {
  readonly resolve?: (name: string) => CommandResolution;
  readonly readCommands: () => {
    readonly runnableCommands: readonly Pick<CommandDefinition, "id" | "title" | "name">[];
    readonly invoke: ComposerCommands["invoke"];
  };
  readonly readCommandLineHandlers: () => ComposerCommandLineHandlers;
  /**
   * Commands that read their arguments off the typed line. Never fall back to a palette act
   * that would drop their arguments.
   */
  readonly lineReadingCommandIds: readonly string[];
}): CommandExecutor {
  return async (line: ComposerCommandLine): Promise<CommandOutcome> => {
    const result = options.resolve?.(line.commandName);
    if (result?.kind === "blocked") return commandUnavailable(line.commandName, result.reason);
    if (result?.kind === "typed") return { status: "send-as-typed" };
    if (result?.kind === "speed")
      return applySpeedCommand(result.choice, splitFirstWord(line.text).rest.trim());
    const commands = options.readCommands();
    const name = result?.word ?? line.commandName;
    const command =
      result?.kind === "answer"
        ? { id: PROVIDER_ANSWER, title: "run /" + line.commandName }
        : commands.runnableCommands.find((candidate) => candidate.id === name);
    if (command === undefined) {
      return commandUnavailable(line.commandName);
    }
    const refusalOf = (failure: unknown) =>
      commandFailure(CONSOLE_COMMAND_REFUSAL_ORIGIN, command, failure);
    try {
      // Argument-reading commands need the typed line. Running their palette act would drop it.
      const handler = options.readCommandLineHandlers().get(command.id);
      if (handler !== undefined) {
        const outcome = await handler(line);
        if (
          outcome.status === "send-as-typed" &&
          result?.kind === "control" &&
          // Workflow resolves its own verbs and saved names before it can recognize the line.
          name !== WORKFLOW_COMMAND_ROOT &&
          !(name === "background" && splitFirstWord(line.text).rest.trim() === "")
        ) {
          return commandUnavailable(line.commandName);
        }
        return outcome.status === "refused"
          ? { ...outcome, refusal: refusalOf(outcome.refusal) }
          : outcome;
      }
      if (result !== undefined || options.lineReadingCommandIds.includes(command.id)) {
        return commandUnavailable(line.commandName, "Open a session to use this command");
      }
      if (splitFirstWord(line.text).rest.length !== 0) return { status: "send-as-typed" };
      const outcome = commands.invoke(command.id);
      if (outcome.status !== "ran") {
        return { status: "send-as-typed" };
      }
      await outcome.completion;
      return { status: "applied" };
    } catch (failure) {
      return { status: "refused", refusal: refusalOf(failure) };
    }
  };
}

/** An empty draft has no session, reply or conversation to copy. */
export function firstLineRefusal(
  spelling: string,
  command: CommandResolution,
): Extract<CommandOutcome, { status: "refused" }> | undefined {
  if (command.kind === "blocked") return commandUnavailable(spelling, command.reason);
  if (
    command.kind === "answer" ||
    (command.kind === "control" &&
      (command.word === "new" || command.word === "copy" || command.word === "fork"))
  ) {
    return commandUnavailable(spelling, "Open a session to use this command");
  }
  return undefined;
}

/** Run a first line with the new session's handlers even before its palette rows mount. */
export function firstLineCommand(
  bridge: PlatformBridge,
  sessionId: SessionId,
  text: string,
  lead: { readonly agentId: string; readonly providerName: ProviderId },
  target: Pick<ComposerProps, "frameStore" | "sessionStore">,
  provider: ProviderSection | undefined,
): ((firstSend: FirstSendDestination | undefined) => Promise<CommandOutcome>) | undefined {
  const commandName = readSlashCommandName(text);
  if (commandName === undefined || commandName.length === 0) {
    return undefined;
  }
  const resolve = (name: string) => resolveCommand(name, commandScope(lead.providerName, provider));
  const command = resolve(commandName);
  if (command.kind === "typed") return undefined;
  const refusal = firstLineRefusal(commandName, command);
  if (refusal) return () => Promise.resolve(refusal);
  return (firstSend) => {
    const handlers = new Map(
      composerLineHandlers(
        {
          operations: workflowStartOperationsOver(bridge),
          sessionId,
          target: { ...target, bridge },
        },
        { bridge, sessionId },
      ),
    );
    const actions = sessionActions({
      bridge,
      sessionId,
      lead: () => ({ ...lead, firstSend }),
      sessionStore: target.sessionStore,
    });
    for (const [word, handler] of actions) handlers.set(word, handler);
    const execute = createConsoleCommandExecutor({
      resolve,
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
    return execute({ commandName, text: text.trim() });
  };
}
