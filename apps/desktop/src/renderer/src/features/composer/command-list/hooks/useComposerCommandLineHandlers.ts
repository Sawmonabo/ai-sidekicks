// The commands one composer runs from its own line, built once for the composer: `/workflow run
// <name>` starts the named workflow in its session and `/compact` compacts it. Send runs a typed
// line through them, and the command list sends a picked row through Send when its command is one
// of them.

import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { useCallback, useContext, useMemo, useState } from "react";
import type { SessionCommandAnswer } from "@ai-sidekicks/contracts/session/controls/methods";
import { callDaemon } from "#renderer/services/daemon/reply.js";

import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import type { ComposerControls } from "#renderer/hooks/useComposerControls.js";
import { SessionDestinationsContext } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { useSessionProject } from "#renderer/store/projects/hooks/useSessionProject.js";
import { mountedActions } from "../console/session.js";
import { applyComposerControl } from "../console/lead.js";
import { CONSOLE_WORDS } from "../console/words.js";
import { commandUnavailable, PROVIDER_ANSWER } from "../console/recognizer.js";
import type { ProviderCommandEnumeration } from "../provider/enumeration.js";
import { splitFirstWord } from "../../slash-command-syntax.js";
import type { FollowedSessionContext } from "../../followed-session-context.js";
import { useRegisterCommands } from "#renderer/registries/commands/hooks/useRegisterCommands.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import { compactCommandDefinition } from "../compaction.js";
import {
  composerLineHandlers,
  daybreakUnavailable,
  type ComposerCommandLineHandlers,
} from "../line-handlers.js";
import type { WorkflowStartOperations } from "../workflow/start-from-line.js";

/** Contribute the composer's line commands while mounted, and hand back their line handlers. */
export function useComposerCommandLineHandlers(
  input: ComposerProps & {
    readonly controls: ComposerControls;
    readonly commandEnumeration?: ProviderCommandEnumeration;
    readonly sessionId: string;
    /** The two calls a typed `/workflow run <name>` makes: the definition read and the start. */
    readonly workflowStartOperations: WorkflowStartOperations;
    /** The session's context reading, whose compaction starting clears a sent `/compact`. */
    readonly sessionContext: FollowedSessionContext;
  },
): {
  readonly commandLineHandlers: ComposerCommandLineHandlers;
  readonly answer: SessionCommandAnswer | undefined;
  readonly dismissAnswer: () => void;
} {
  const [answer, setAnswer] = useState<SessionCommandAnswer>();
  const dismissAnswer = useCallback(() => setAnswer(undefined), []);
  const { bridge, workflowStartOperations, sessionContext } = input;
  const sessionId = readSessionId(input.sessionId);
  const locked = useConversationLock() !== undefined;
  const commands = useMemo(
    () => (locked || sessionId === undefined ? [] : [compactCommandDefinition(bridge, sessionId)]),
    [bridge, locked, sessionId],
  );
  useRegisterCommands("composer-compaction", commands);
  const destinations = useContext(SessionDestinationsContext);
  const { session, project } = useSessionProject(
    sessionDirectoryFeedFor(bridge),
    projectListFeedFor(bridge),
    input.sessionId,
  );
  const handlers = new Map(
    composerLineHandlers(
      { operations: workflowStartOperations, sessionId: input.sessionId, target: input },
      sessionId === undefined ? undefined : { bridge, sessionId, sessionContext },
      input.controls,
    ),
  );
  if (sessionId !== undefined) {
    for (const [name, handler] of mountedActions({
      ...input,
      sessionId,
      session,
      project,
      destinations,
    })) {
      handlers.set(name, handler);
    }
  }
  for (const [word] of CONSOLE_WORDS) {
    if (word === "daybreak" || handlers.has(word)) continue;
    handlers.set(word, async (line) => {
      const argument = splitFirstWord(line.text).rest.trim();
      return (
        applyComposerControl(input.controls, word, argument) ??
        commandUnavailable(line.commandName, input.controls.read(word)?.unavailable)
      );
    });
  }
  if (sessionId !== undefined) {
    handlers.set(PROVIDER_ANSWER, async (line) => {
      const before = input.commandEnumeration?.snapshot();
      const reply = await callDaemon(bridge, PROVIDER_ANSWER, {
        sessionId,
        text: line.text,
      });
      if (reply.status === "refused") return reply;
      const result = reply.value;
      if (
        result.status !== "answered" &&
        before?.phase === "served" &&
        input.commandEnumeration?.snapshot() !== before
      ) {
        return commandUnavailable(line.commandName, "The command list changed. Try again");
      }
      switch (result.status) {
        case "notAnswered":
          return line.commandName === "daybreak"
            ? daybreakUnavailable()
            : { status: "send-as-typed" };
        case "applyControl": {
          const handler = handlers.get(result.word);
          if (handler === undefined || result.word === PROVIDER_ANSWER)
            return commandUnavailable(line.commandName);
          const outcome = await handler({
            commandName: result.word,
            text: "/" + result.word + " " + result.value,
          });
          return outcome.status === "send-as-typed" ? commandUnavailable(result.word) : outcome;
        }
        case "choose":
        case "answered":
          setAnswer(result);
          return { status: "applied" };
      }
    });
  }
  return { commandLineHandlers: handlers, answer, dismissAnswer };
}
