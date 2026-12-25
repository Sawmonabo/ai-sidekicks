import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { ComposerControls } from "#renderer/hooks/useComposerControls.js";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import type { SessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { readSessionWorkspace } from "#renderer/services/daemon/session/workspace.js";
import { showReview } from "#renderer/services/daemon/session/open-changes.js";
import {
  inspectorRequests,
  toggleAutoMemory,
} from "#renderer/services/daemon/session/inspector.js";
import { voices } from "#renderer/services/voice/controller.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionProject } from "#renderer/store/projects/hooks/useSessionProject.js";
import { readCanMoveToBackground, requestMoveToBackground } from "../../background-requests.js";
import type { FollowedSessionContext } from "../../followed-session-context.js";
import { splitFirstWord } from "../../slash-command-syntax.js";
import { readComposerTarget } from "../../target.js";
import type { CommandExecutor, CommandOutcome } from "../../types.js";
import { goalCommand } from "../goal.js";
import { readComposerCommands } from "../registry-view.js";
import type { ConsoleWord } from "./words.js";

const AS_TYPED = { status: "send-as-typed" } as const;
const APPLIED = { status: "applied" } as const;

/** The target words accepted by both the completion list and the review sender. */
export const REVIEW_TARGETS = ["working tree", "staged", "branch"] as const;

/** Commands that can run as soon as a session exists, before its controls mount. */
export function sessionActions({
  bridge,
  sessionId,
  sessionStore,
  lead,
  controls,
}: SessionActions): Map<string, CommandExecutor> {
  const actions = new Map<string, CommandExecutor>();
  actions.set("voice", async (line) => {
    const argument = splitFirstWord(line.text).rest.trim();
    const applied =
      argument === "settings"
        ? controls?.apply("voice", argument)
        : voices.acquire(bridge).command(sessionId, argument);
    return applied ? APPLIED : AS_TYPED;
  });
  actions.set("goal", async (line) => {
    const command = goalCommand(bridge, sessionId, lead(), line.text);
    return command === undefined ? AS_TYPED : settled(await command());
  });
  actions.set("btw", async (line) => {
    const question = splitFirstWord(line.text).rest.trim();
    return question === ""
      ? AS_TYPED
      : settled(await callDaemon(bridge, "session.sideQuestion.ask", { sessionId, question }));
  });
  actions.set("rename", async (line) => {
    const name = splitFirstWord(line.text).rest.trim();
    return name === ""
      ? AS_TYPED
      : settled(await callDaemon(bridge, "session.rename", { sessionId, name }));
  });
  actions.set("review", async (line) => {
    const word = splitFirstWord(line.text).rest.trim().toLowerCase();
    const choice = REVIEW_TARGETS.find((candidate) => candidate === word);
    if (choice === undefined) return AS_TYPED;
    return settled(
      await callDaemon(bridge, "session.codeReview.start", {
        sessionId,
        target: choice === "working tree" ? "workingTree" : choice,
        clientIdempotencyKey: crypto.randomUUID(),
      }),
    );
  });
  actions.set("reload", async (line) => {
    if (splitFirstWord(line.text).rest.trim() !== "") return AS_TYPED;
    return settled(await callDaemon(bridge, "session.definition.reload", { sessionId }));
  });
  actions.set("pause-memory", async (line) => {
    if (splitFirstWord(line.text).rest.trim() !== "") return AS_TYPED;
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
      readonly sessionContext: FollowedSessionContext;
    },
): Map<string, CommandExecutor> {
  const { sessionId, sessionStore, bridge, project, session, controls, destinations } = input;
  const actions = sessionActions({
    sessionId,
    sessionStore,
    bridge,
    controls,
    lead: () => readComposerTarget(sessionStore).agentId,
  });
  const press = (word: ConsoleWord, act: () => boolean): void => {
    actions.set(word, async (line) =>
      splitFirstWord(line.text).rest.trim() === "" && act() ? APPLIED : AS_TYPED,
    );
  };
  actions.set("diff", async (line) => {
    if (session?.shape !== "project" || splitFirstWord(line.text).rest.trim() !== "")
      return AS_TYPED;
    const panes = input.frameStore.paneOpenRequests;
    const { signal, finish } = panes.beginFileOpen(sessionId);
    try {
      const workspace = await readSessionWorkspace(bridge, sessionId, { signal });
      if (isReadAbandoned(signal)) return { status: "not-run" };
      if (workspace.status === "refused") return workspace;
      if (workspace.value === undefined) return AS_TYPED;
      const changes = await callDaemon(
        bridge,
        "git.diff.read",
        { sessionId, scope: "changes" },
        { signal },
      );
      if (isReadAbandoned(signal)) return { status: "not-run" };
      if (changes.status === "refused") return changes;
      if (changes.value.files.length === 0) return AS_TYPED;
      showReview(input.frameStore, sessionStore, workspace.value, changes);
      return APPLIED;
    } finally {
      finish();
    }
  });
  actions.set("copy", async (line) => {
    const value = splitFirstWord(line.text).rest.trim();
    if (value !== "" && !/^[1-9]\d*$/u.test(value)) return AS_TYPED;
    return sessionStore.composerRequests.transcript?.copy(value === "" ? 1 : Number(value))
      ? APPLIED
      : AS_TYPED;
  });
  actions.set("fork", async (line) =>
    sessionStore.composerRequests.transcript?.fork(splitFirstWord(line.text).rest.trim())
      ? APPLIED
      : AS_TYPED,
  );
  actions.set("new", async (line) => {
    if (destinations === undefined || (session?.shape === "project" && project === undefined))
      return AS_TYPED;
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
    press(word, () => {
      const opened = readComposerCommands(input.route).invoke("paneLayout.openInspector");
      if (opened.status !== "ran") return false;
      inspectorRequests(sessionStore).open(word);
      return true;
    });
  }
  press("background", () => {
    if (!readCanMoveToBackground()) return false;
    requestMoveToBackground();
    return true;
  });
  actions.set("autocompact", async (line) => {
    const argument = splitFirstWord(line.text).rest.trim().toLowerCase();
    if (argument === "") return controls.apply("autocompact", "") ? APPLIED : AS_TYPED;
    const reading = input.sessionContext.readNewest();
    if (reading === undefined || reading.usage === null) return AS_TYPED;
    const bound = reading.compaction;
    const match = /^(\d+(?:\.\d+)?)(k|m|%)?$/u.exec(argument);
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
        bound.bottomStopPercent === null ||
        percent < bound.bottomStopPercent ||
        percent > bound.topStopPercent)
    )
      return AS_TYPED;
    return settled(await callDaemon(bridge, "session.autoCompact.update", { sessionId, percent }));
  });
  return actions;
}

interface SessionActions {
  readonly controls?: ComposerControls;
  readonly bridge: PlatformBridge;
  readonly sessionStore?: ComposerProps["sessionStore"];
  readonly sessionId: SessionId;
  readonly lead: () => string | undefined;
}

function settled(reply: DaemonReply<unknown>): CommandOutcome {
  return reply.status === "refused" ? reply : APPLIED;
}
