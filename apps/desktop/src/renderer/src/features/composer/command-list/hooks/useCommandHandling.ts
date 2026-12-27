// The send bar's command handling: the recognizer and the executor it is handed about a typed
// `/name`, built in one place.

import { useCallback, useContext, useMemo } from "react";
import { ProviderSectionsContext } from "#renderer/store/providers/hooks/useProviderSections.js";
import type { ComposerTarget } from "../../target.js";

import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import type { ComposerControls } from "#renderer/hooks/useComposerControls.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import type { CommandExecutor } from "../../types.js";
import type { ConsoleCommandPredicate } from "../../draft-line/send/resolutions.js";
import { createConsoleCommandExecutor } from "../console/executor.js";
import { commandScope, resolveCommand, type CommandResolution } from "../console/recognizer.js";
import { LINE_READING_COMMAND_IDS, type ComposerCommandLineHandlers } from "../line-handlers.js";
import type { ProviderCommandEnumeration } from "../provider/enumeration.js";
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
  readonly controls?: ComposerControls | undefined;
  readonly commandLineHandlers: ComposerCommandLineHandlers;
}): CommandHandling {
  const { route, commandLineHandlers, commandEnumeration, readTarget } = options;
  const sections = useContext(ProviderSectionsContext)?.state;
  const providerRef = useLatestRef({
    readTarget,
    sections,
    commandEnumeration,
    controls: options.controls,
  });
  const resolve = useCallback(
    (name: string): CommandResolution => {
      const current = providerRef.current;
      const target = current.readTarget();
      const providerName = target?.providerName;
      const section =
        current.sections?.status === "served"
          ? current.sections.sections.find((entry) => entry.provider === providerName)
          : undefined;
      const state = current.commandEnumeration.snapshot();
      const list =
        state.phase === "served" && state.list.sessionId === target?.sessionId
          ? state.list
          : undefined;
      const result = resolveCommand(
        name,
        commandScope(providerName, section, list, current.controls?.read("fast")),
      );
      // Opening a new session must not swallow an exact custom /new on a pending read.
      if (name === "new" && target && !list)
        return { kind: "blocked", reason: "Wait for this session’s commands to load" };
      return result;
    },
    [providerRef],
  );
  const handlersRef = useLatestRef(commandLineHandlers);
  const readCommands = useCallback(
    () => readComposerCommands(route, handlersRef.current),
    [route, handlersRef],
  );
  const recognizeName = useCallback<ConsoleCommandPredicate>(
    (commandName) => resolve(commandName).kind !== "typed",
    [resolve],
  );
  const commandExecutor = useMemo(
    () =>
      createConsoleCommandExecutor({
        resolve,
        readCommands,
        readCommandLineHandlers: () => handlersRef.current,
        lineReadingCommandIds: LINE_READING_COMMAND_IDS,
      }),
    [readCommands, handlersRef, resolve],
  );
  return { recognizeConsoleCommand: recognizeName, commandExecutor };
}
