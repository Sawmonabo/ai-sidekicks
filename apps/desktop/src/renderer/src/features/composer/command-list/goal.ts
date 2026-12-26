import type { AgentId } from "@ai-sidekicks/contracts/agent/definition";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { commandFailedRefusal, commandFailure } from "#renderer/registries/commands/refusal.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { readSlashCommandName, splitFirstWord } from "../slash-command-syntax.js";
import { CONSOLE_COMMAND_REFUSAL_ORIGIN } from "./console/recognizer.js";
import { consoleWord } from "./console/words.js";

/** Keep the typed line when the target cannot run goal commands or is editing a message. */
export function blockedGoalCommand(
  line: string,
  reason: "editing" | "shared",
  provider: ProviderSection | undefined,
): Refusal | undefined {
  if (!isGoalLine(line, provider)) return undefined;
  return commandFailedRefusal(
    CONSOLE_COMMAND_REFUSAL_ORIGIN,
    { title: "run /goal" },
    reason === "editing"
      ? "Finish editing the message first"
      : "This Sidekick shares its parent’s conversation",
  );
}

/** Capture the goal command and its exact recipient before joining the send order. */
export function goalCommand(
  bridge: PlatformBridge,
  session: string,
  agent: string | undefined,
  line: string,
  provider: ProviderSection | undefined,
): (() => Promise<DaemonReply<unknown>>) | undefined {
  if (!isGoalLine(line, provider)) return undefined;
  return () => runGoalCommand(bridge, session, agent, line);
}

/** The command resolver already matched the spelling on the selected conversation. */
export async function runGoalCommand(
  bridge: PlatformBridge,
  session: string,
  agent: string | undefined,
  line: string,
): Promise<DaemonReply<unknown>> {
  const text = splitFirstWord(line).rest.trim();
  const control = text === "" ? "read" : text === "pause" || text === "resume" ? text : undefined;
  const title = `${control ?? (text === "clear" ? "clear" : "change")} goal`;
  if (agent === undefined) {
    return {
      status: "refused",
      refusal: commandFailedRefusal(
        CONSOLE_COMMAND_REFUSAL_ORIGIN,
        { title },
        "Conversation unavailable",
      ),
    };
  }
  const sessionId = heldIdAsWireId<SessionId>(session);
  const agentId = heldIdAsWireId<AgentId>(agent);
  const target = { sessionId, agentId };
  const reply = await (control !== undefined
    ? callDaemon(bridge, "session.goal.control", { ...target, control })
    : text === "clear"
      ? callDaemon(bridge, "session.goal.clear", target)
      : callDaemon(bridge, "session.goal.update", { ...target, goal: { text } }));
  return reply.status === "refused"
    ? {
        status: "refused",
        refusal: commandFailure(
          CONSOLE_COMMAND_REFUSAL_ORIGIN,
          { id: "goal", title },
          reply.refusal,
        ),
      }
    : reply;
}

function isGoalLine(line: string, provider: ProviderSection | undefined): boolean {
  const name = readSlashCommandName(line);
  return name !== undefined && consoleWord(name, provider) === "goal";
}
