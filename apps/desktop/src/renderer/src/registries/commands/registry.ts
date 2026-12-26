// One command list for all windows. The palette keeps the offers it opened on while the registry
// rechecks availability at the press, so a withdrawn action cannot run or shift a neighbor.

import { lossyStringify } from "#renderer/lib/wire/errors.js";

import { appFuzzyMatcher, matchesName } from "#renderer/lib/fuzzy-matcher.js";
import { KeyedRegistry } from "#renderer/lib/keyed-registry.js";
import type { CommandDefinition, CommandFolder } from "./definition.js";
import {
  compareCommandsForDisplay,
  rankCommandsForEmptyQuery,
  rankCommandsForQuery,
  type CommandSearchResult,
} from "./ranking.js";
import { WhenClauseCache } from "./when-clause/cache.js";
import { type WhenClauseContext } from "./when-clause/semantics.js";

/** What happened when a caller asked the registry to run a command. */
export type CommandInvocationOutcome =
  | {
      readonly status: "ran";
      readonly commandId: string;
      /** The command that ran, whose name its failure line reads. */
      readonly command: CommandDefinition;
      readonly completion: Promise<void>;
    }
  | { readonly status: "unknown-command"; readonly commandId: string }
  | { readonly status: "hidden-in-context"; readonly commandId: string }
  | { readonly status: "unavailable"; readonly commandId: string };

/** Commands shared by the windows, filtered against each window's own context. */
export class CommandRegistry {
  readonly #commandsById = new KeyedRegistry<string, CommandDefinition>({
    duplicatePolicy: "throw",
    describeWhat: "command",
    duplicateHint:
      "two contributors cannot claim one id, because the winner would be decided by module " +
      "evaluation order",
  });
  readonly #recentCommandIds: string[] = [];
  readonly #whenClauses = new WhenClauseCache();

  /** Registers one command. Throws `DuplicateRegistrationError` on a repeated id. */
  public register(command: CommandDefinition): void {
    this.#commandsById.register(command.id, command);
  }

  /** Registers a set atomically: every id is checked first, so a duplicate changes nothing. */
  public registerAll(commands: readonly CommandDefinition[]): void {
    this.#commandsById.registerAll(commands.map((command) => [command.id, command]));
  }

  /** Removes a command and drops it from recents. Returns whether it was registered. */
  public unregister(commandId: string): boolean {
    const removed = this.#commandsById.unregister(commandId);
    const recentIndex = this.#recentCommandIds.indexOf(commandId);
    if (recentIndex >= 0) {
      this.#recentCommandIds.splice(recentIndex, 1);
    }
    return removed;
  }

  public has(commandId: string): boolean {
    return this.#commandsById.has(commandId);
  }

  public get(commandId: string): CommandDefinition | undefined {
    return this.#commandsById.get(commandId);
  }

  /** Every registered command, in registration order, ignoring visibility. */
  public all(): readonly CommandDefinition[] {
    return this.#commandsById.all();
  }

  /** Every command offered in this context, ordered by group then title. */
  public commandsFor(context: WhenClauseContext): readonly CommandDefinition[] {
    const visible: CommandDefinition[] = [];
    for (const command of this.#commandsById.all()) {
      if (this.#whenClauses.evaluate(command.when, context) && command.isUnavailable !== true) {
        visible.push(command);
      }
    }
    visible.sort(compareCommandsForDisplay);
    return visible;
  }

  /** Moves a registered command to the front of recents; ignores unknown ids. */
  public recordInvocation(commandId: string): void {
    if (!this.#commandsById.has(commandId)) {
      return;
    }
    const existingIndex = this.#recentCommandIds.indexOf(commandId);
    if (existingIndex >= 0) {
      this.#recentCommandIds.splice(existingIndex, 1);
    }
    this.#recentCommandIds.unshift(commandId);
    if (this.#recentCommandIds.length > COMMAND_PALETTE_RECENTS_CAP) {
      this.#recentCommandIds.length = COMMAND_PALETTE_RECENTS_CAP;
    }
  }

  /**
   * Runs a command by id, failing closed on visibility. Returns the command's promise
   * without awaiting it, so a key handler never blocks on a long-lived dialog; a synchronous
   * throw from `run` becomes a rejected `completion` instead of aborting the key dispatch.
   */
  public invoke(
    commandId: string,
    context: WhenClauseContext,
    folder?: CommandFolder,
    origin?: "shortcut",
  ): CommandInvocationOutcome {
    const command = this.#commandsById.get(commandId);
    if (command === undefined) {
      return { status: "unknown-command", commandId };
    }
    if (!this.#whenClauses.evaluate(command.when, context)) {
      return { status: "hidden-in-context", commandId };
    }
    if (command.isUnavailable === true || command.disabledReason !== undefined) {
      // Before `recordInvocation`: a row that did not run must not move to the top of recents.
      return { status: "unavailable", commandId };
    }
    this.recordInvocation(commandId);
    let completion: Promise<void>;
    try {
      completion = Promise.resolve(command.run(folder, origin));
    } catch (error) {
      // `String(...)` throws on a null-prototype value, which would escape `invoke`.
      completion = Promise.reject(
        error instanceof Error ? error : new Error(lossyStringify(error)),
      );
    }
    return { status: "ran", commandId, command, completion };
  }

  /** Search only the commands offered at open, preserving their order and recency until close. */
  public paletteSearch(
    visibleCommands: readonly CommandDefinition[],
  ): (query: string) => readonly CommandSearchResult[] {
    const recentRankById = new Map(this.#recentCommandIds.map((id, rank) => [id, rank]));
    return (query) => {
      const trimmedQuery = query.trim();
      if (trimmedQuery.length === 0)
        return rankCommandsForEmptyQuery(visibleCommands, recentRankById);
      if (!appFuzzyMatcher.isReady) {
        return rankCommandsForEmptyQuery(
          visibleCommands.filter((command) => matchesName(command.title, trimmedQuery)),
          recentRankById,
        );
      }
      return rankCommandsForQuery(visibleCommands, trimmedQuery, recentRankById);
    };
  }
}

/** How many recently run commands the palette remembers. */
const COMMAND_PALETTE_RECENTS_CAP = 8;

/** The app's command registry. */
export const commandRegistry: CommandRegistry = new CommandRegistry();
