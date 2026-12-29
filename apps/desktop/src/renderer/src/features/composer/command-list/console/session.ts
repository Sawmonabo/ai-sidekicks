import type { FirstSendDestination } from "@ai-sidekicks/contracts/run/queue";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { ComposerControls } from "#renderer/hooks/useComposerControls.js";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import { commandFailedRefusal } from "#renderer/registries/commands/refusal.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import type { SessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { readSessionWorkspace } from "#renderer/services/daemon/session/workspace.js";
import { readComparison } from "#renderer/services/daemon/session/comparison.js";
import { showSelectedChanges } from "#renderer/services/daemon/session/open-changes.js";
import { toggleAutoMemory } from "#renderer/services/daemon/session/inspector.js";
import { voices } from "#renderer/services/voice/controller.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionProject } from "#renderer/store/projects/hooks/useSessionProject.js";
import { readCanMoveToBackground, requestMoveToBackground } from "../../background-requests.js";
import { splitFirstWord } from "../../slash-command-syntax.js";
import { readComposerTarget, type ComposerTarget } from "../../target.js";
import type { CommandExecutor, CommandOutcome } from "../../types.js";
import type { CompactionInput } from "../compaction.js";
import { runGoalCommand } from "../goal.js";
import { inspectFromComposer } from "../registry-view.js";
import { commandUnavailable, CONSOLE_COMMAND_REFUSAL_ORIGIN } from "./recognizer.js";
import type { ConsoleWord } from "./words.js";

const AS_TYPED = { status: "send-as-typed" } as const;
const APPLIED = { status: "applied" } as const;

/** The target words accepted by both the completion list and the review sender. */
export const REVIEW_TARGETS = [
  { name: "working tree", target: "workingTree", aliases: [] },
  { name: "staged", target: "staged", aliases: [] },
  { name: "branch", target: "branch", aliases: ["this branch"] },
] as const;

/** Commands that can run as soon as a session exists, before its controls mount. */
export function sessionActions({
  bridge,
  sessionId,
  sessionStore,
  lead,
  controls,
}: SessionActions): Map<string, CommandExecutor> {
  const actions = new Map<string, CommandExecutor>();
  actions.set("background", async () => AS_TYPED);
  actions.set("voice", async (line) => {
    const argument = splitFirstWord(line.text).rest.trim().toLowerCase();
    if (argument === "" || argument === "settings") {
      if (await controls?.apply("voice", argument)) return APPLIED;
    } else {
      const controller = voices.acquireIfLive(bridge);
      if (!controller) return { status: "not-run" };
      const result = controller.command(sessionId, argument);
      if (result) return (await result) ? APPLIED : { status: "not-run" };
    }
    return commandUnavailable(line.commandName, "This voice action isn’t available");
  });
  actions.set("goal", async (line) => {
    const { agentId, providerName, firstSend } = lead();
    return settled(
      await runGoalCommand(bridge, sessionStore, agentId, line.text, {
        providerId: providerName,
        firstSend,
      }),
    );
  });
  actions.set("btw", async (line) => {
    const question = splitFirstWord(line.text).rest.trim();
    return question === ""
      ? commandUnavailable(line.commandName, "Enter a side question")
      : settled(await callDaemon(bridge, "session.sideQuestion.ask", { sessionId, question }));
  });
  actions.set("rename", async (line) => {
    const name = splitFirstWord(line.text).rest.trim();
    return name === ""
      ? commandUnavailable(line.commandName, "Enter a session name")
      : settled(await callDaemon(bridge, "session.rename", { sessionId, name }));
  });
  actions.set("review", async (line) => {
    const word = splitFirstWord(line.text).rest.trim().toLowerCase();
    if (word === "" && (await controls?.apply("review", ""))) return APPLIED;
    const choice = REVIEW_TARGETS.find(
      (candidate) => candidate.name === word || candidate.aliases.some((alias) => alias === word),
    );
    if (choice === undefined)
      return commandUnavailable(line.commandName, "Choose working tree, staged or branch");
    return settled(
      await callDaemon(bridge, "session.codeReview.start", {
        sessionId,
        target: choice.target,
        clientIdempotencyKey: crypto.randomUUID(),
      }),
    );
  });
  actions.set("reload", async (line) => {
    if (splitFirstWord(line.text).rest.trim() !== "")
      return commandUnavailable(line.commandName, "Use /reload without arguments");
    return settled(await callDaemon(bridge, "session.definition.reload", { sessionId }));
  });
  actions.set("pause-memory", async (line) => {
    if (splitFirstWord(line.text).rest.trim() !== "")
      return commandUnavailable(line.commandName, "Use /pause-memory without arguments");
    const reply = await callDaemon(bridge, "session.memory.read", { sessionId });
    if (reply.status === "refused") return reply;
    return settled(await toggleAutoMemory(bridge, sessionId, reply.value.autoMemory, sessionStore));
  });
  return actions;
}

/** Presses use the current chips, panes and project of this composer only. */
export function mountedActions(
  input: ComposerProps &
    SessionProject & {
      readonly sessionId: SessionId;
      readonly controls: ComposerControls;
      readonly destinations: SessionDestinations | undefined;
    },
): Map<string, CommandExecutor> {
  const { sessionId, sessionStore, bridge, project, session, controls, destinations } = input;
  const actions = sessionActions({
    sessionId,
    sessionStore,
    bridge,
    controls,
    lead: () => readComposerTarget(sessionStore),
  });
  const press = (word: ConsoleWord, act: () => boolean): void => {
    actions.set(word, async (line) =>
      splitFirstWord(line.text).rest.trim() === "" && act() ? APPLIED : AS_TYPED,
    );
  };
  actions.set("diff", async (line) => {
    if (session?.shape !== "project" || splitFirstWord(line.text).rest.trim() !== "")
      return commandUnavailable(
        line.commandName,
        "Use /diff in a project session without arguments",
      );
    const panes = input.frameStore.paneOpenRequests;
    const { signal, finish } = panes.beginFileOpen(sessionId);
    try {
      const workspace = await readSessionWorkspace(bridge, sessionId, { signal });
      if (isReadAbandoned(signal)) return { status: "not-run" };
      if (workspace.status === "refused") return workspace;
      if (workspace.value === undefined)
        return commandUnavailable(line.commandName, "No workspace is available");
      const changes = await readComparison(bridge, { sessionId, scope: "changes" }, signal);
      if (isReadAbandoned(signal)) return { status: "not-run" };
      if (changes.status === "refused") return changes;
      if (changes.value.fileCount === 0) {
        changes.value.release();
        return commandUnavailable(line.commandName, "No changes to show");
      }
      const refusal = showSelectedChanges(input.frameStore, sessionStore, changes.value);
      return refusal ? { status: "refused", refusal } : APPLIED;
    } finally {
      finish();
    }
  });
  actions.set("copy", async (line) => {
    const value = splitFirstWord(line.text).rest.trim();
    if (value !== "" && (!/^[1-9]\d*$/u.test(value) || !Number.isSafeInteger(Number(value))))
      return commandUnavailable(line.commandName, "Enter a reply number");
    return sessionStore.composerRequests.transcript?.copy(value === "" ? 1 : Number(value))
      ? APPLIED
      : commandUnavailable(line.commandName, "That reply isn’t available");
  });
  actions.set("fork", async (line) =>
    sessionStore.composerRequests.transcript?.fork(splitFirstWord(line.text).rest.trim())
      ? APPLIED
      : commandUnavailable(line.commandName),
  );
  actions.set("new", async (line) => {
    if (destinations === undefined || (session?.shape === "project" && project === undefined))
      return commandUnavailable(line.commandName, "The project isn’t ready");
    const name = splitFirstWord(line.text).rest.trim();
    if (name !== "") {
      const renamed = await callDaemon(bridge, "session.rename", { sessionId, name });
      if (renamed.status === "refused") return renamed;
    }
    destinations.openDraft(project);
    return APPLIED;
  });
  press("sidekicks", () => {
    input.frameStore.paneOpenRequests.request({ sessionId, address: { kind: "agents" } });
    return true;
  });
  for (const word of ["status", "context", "usage", "memory", "hooks"] as const) {
    actions.set(word, async (line) => {
      if (splitFirstWord(line.text).rest.trim() !== "") return commandUnavailable(line.commandName);
      return inspectFromComposer(input, word) ? APPLIED : commandUnavailable(line.commandName);
    });
  }
  press("background", () => {
    if (!readCanMoveToBackground()) return false;
    requestMoveToBackground();
    return true;
  });
  return actions;
}

/** Use the mounted preview for a bare command. Only a session reading can authorize a change. */
export function autoCompactCommand(
  input: CompactionInput | undefined,
  controls: ComposerControls | undefined,
): CommandExecutor {
  const unavailable = (cause: string): CommandOutcome => ({
    status: "refused",
    refusal: commandFailedRefusal(
      CONSOLE_COMMAND_REFUSAL_ORIGIN,
      { title: "Set the compaction limit" },
      cause,
    ),
  });
  return async (line) => {
    const argument = splitFirstWord(line.text).rest.trim().toLowerCase();
    const match = /^(\d+(?:\.\d+)?)(k|m|%)?$/u.exec(argument);
    if (argument !== "" && argument !== "auto" && match === null)
      return unavailable("Enter a percentage, a size like 500k, or auto");
    const reading = input?.sessionContext?.readNewest();
    const bound = reading?.compaction;
    if (bound === null) return unavailable("The provider hasn’t reported a limit");
    if (argument === "") {
      return (await controls?.apply("autocompact", ""))
        ? APPLIED
        : unavailable("The compaction slider isn’t available");
    }
    if (
      input === undefined ||
      reading === undefined ||
      bound === undefined ||
      reading.usage === null ||
      bound.bottomStopPercent === null
    )
      return unavailable("Range opens after the first reply");
    const number = Number(match?.[1]);
    const percent =
      argument === "auto"
        ? null
        : match?.[2] === "k" || match?.[2] === "m"
          ? Math.round(
              (number * (match[2] === "m" ? 1000000 : 1000) * 100) / bound.modelWindowTokens,
            )
          : number;
    if (
      percent !== null &&
      (!Number.isFinite(percent) ||
        percent < bound.bottomStopPercent ||
        percent > bound.topStopPercent)
    )
      return unavailable("Choose a value within the slider’s range");
    return settled(
      await callDaemon(input.bridge, "session.autoCompact.update", {
        sessionId: input.sessionId,
        provider: reading.provider,
        modelWindowTokens: bound.modelWindowTokens,
        percent,
      }),
    );
  };
}

interface SessionActions {
  readonly controls?: ComposerControls;
  readonly bridge: PlatformBridge;
  readonly sessionStore: ComposerProps["sessionStore"];
  readonly sessionId: SessionId;
  readonly lead: () => Pick<ComposerTarget, "agentId" | "providerName"> & {
    readonly firstSend?: FirstSendDestination | undefined;
  };
}

function settled(reply: DaemonReply<unknown>): CommandOutcome {
  return reply.status === "refused" ? reply : APPLIED;
}
