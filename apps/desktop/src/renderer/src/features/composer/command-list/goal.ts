import type { AgentId } from "@ai-sidekicks/contracts/agent/definition";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { readSlashCommandName, splitFirstWord } from "../slash-command-syntax.js";

/** Capture the addressed agent before joining its send order. Bare /goal goes through as typed. */
export function goalCommand(
  bridge: PlatformBridge,
  session: string,
  agent: string | undefined,
  line: string,
): (() => Promise<DaemonReply<unknown>>) | undefined {
  if (agent === undefined || readSlashCommandName(line) !== "goal") return undefined;
  const text = splitFirstWord(line).rest.trim();
  if (text === "") return undefined;
  const sessionId = heldIdAsWireId<SessionId>(session);
  const agentId = heldIdAsWireId<AgentId>(agent);
  return text === "clear"
    ? () => callDaemon(bridge, "session.goal.clear", { sessionId, agentId })
    : () => callDaemon(bridge, "session.goal.update", { sessionId, agentId, goal: { text } });
}
