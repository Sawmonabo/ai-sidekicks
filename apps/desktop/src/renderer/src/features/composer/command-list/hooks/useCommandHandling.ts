// The send bar's command handling: the recognizer and the executor it is handed about a typed
// `/name`, built in one place.

import { useCallback, useContext, useMemo } from "react";
import { ProviderSectionsContext } from "#renderer/store/providers/hooks/useProviderSections.js";
import type { ComposerTarget } from "../../target.js";

import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import type { CommandExecutor } from "../../types.js";
import type { ConsoleCommandPredicate } from "../../draft-line/send/resolutions.js";
import { createConsoleCommandExecutor } from "../console/executor.js";
import { recognizeConsoleCommand } from "../console/recognizer.js";
import { LINE_READING_COMMAND_IDS, type ComposerCommandLineHandlers } from "../line-handlers.js";
import type { ProviderCommandEnumeration } from "../provider/enumeration.js";
import { consoleWord } from "../console/words.js";
import { providerOwns } from "../entries.js";
import { readComposerCommands } from "../registry-view.js";

/**
 * What the send bar is handed about a typed `/name`. The recognizer and executor read the same
 * commands thunk, so a name one claims is never run against another registry.
 */
export interface CommandHandling {
  readonly recognizeConsoleCommand: ConsoleCommandPredicate;
  readonly commandExecutor: CommandExecutor;
}

/** Build the send bar's recognizer and executor. */
export function useCommandHandling(options: {
  readonly route: AppRoute;
  readonly readTarget: () => ComposerTarget | undefined;
  readonly commandEnumeration: ProviderCommandEnumeration;
  readonly commandLineHandlers: ComposerCommandLineHandlers;
}): CommandHandling {
  const { route, commandLineHandlers, commandEnumeration, readTarget } = options;
  const sections = useContext(ProviderSectionsContext)?.state;
  const providerRef = useLatestRef({ readTarget, sections });
  const readProvider = useCallback(() => {
    const current = providerRef.current;
    const provider = current.readTarget()?.providerName;
    return current.sections?.status === "served"
      ? current.sections.sections.find((section) => section.provider === provider)
      : undefined;
  }, [providerRef]);
  const handlersRef = useLatestRef(commandLineHandlers);
  const readCommands = useCallback(
    () => readComposerCommands(route, handlersRef.current),
    [route, handlersRef],
  );
  const recognizeName = useCallback<ConsoleCommandPredicate>(
    (commandName) => {
      const normalized =
        consoleWord(commandName, readProvider()) ??
        (handlersRef.current.has(commandName) ? commandName : undefined);
      const state = commandEnumeration.snapshot();
      return (
        normalized !== undefined &&
        (normalized === "goal" ||
          !providerOwns(state.phase === "served" ? state.list : undefined, commandName)) &&
        recognizeConsoleCommand(normalized, {
          runnableCommandIds: readCommands().runnableCommandIds,
        })
      );
    },
    [readCommands, commandEnumeration, handlersRef, readProvider],
  );
  const commandExecutor = useMemo(
    () =>
      createConsoleCommandExecutor({
        readProvider,
        readCommands,
        readCommandLineHandlers: () => handlersRef.current,
        lineReadingCommandIds: LINE_READING_COMMAND_IDS,
      }),
    [readCommands, handlersRef, readProvider],
  );
  return { recognizeConsoleCommand: recognizeName, commandExecutor };
}
