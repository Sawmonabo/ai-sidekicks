import type {
  SessionAutoMemory,
  SessionAutoMemoryUpdateResponse,
} from "@ai-sidekicks/contracts/session/inspector";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { Emitter } from "#renderer/lib/emitter.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { callDaemon, type DaemonReply } from "../reply.js";

const MEMORY_CHANGES = new HeldValueKey<Emitter<void>>();

/** The Inspector switch and slash command both refresh the mounted memory reading. */
export function autoMemoryChanges(session: SessionStore): Emitter<void> {
  return session.heldValues.valueOf(MEMORY_CHANGES, () => new Emitter<void>("auto memory"));
}

/** A saved choice can be reversed even when the provider keeps a different value. */
export function autoMemoryChoice(memory: SessionAutoMemory): boolean | undefined {
  return memory.requested ?? memory.enabledAtNextTurn ?? memory.reading.enabled;
}

/** The switch and slash command flip the same session choice. */
export async function toggleAutoMemory(
  bridge: PlatformBridge,
  sessionId: SessionId,
  memory: SessionAutoMemory,
  session?: SessionStore,
): Promise<DaemonReply<SessionAutoMemoryUpdateResponse>> {
  const choice = autoMemoryChoice(memory);
  if (choice === undefined) {
    const detail =
      memory.reading.state === "listedAtNextStart"
        ? "Listed from the next message"
        : "Couldn't load auto memory";
    return unavailable(detail);
  }
  const reply = await callDaemon(bridge, "session.autoMemory.update", {
    sessionId,
    enabled: !choice,
  });
  // Even a failed press may have reached the provider or the session store.
  if (session !== undefined) autoMemoryChanges(session).emit();
  if (reply.status === "served") {
    const result = reply.value.appliesAt;
    if (result.state === "unavailable") {
      return unavailable(result.reason);
    }
  }
  return reply;
}

function unavailable(detail: string): DaemonReply<SessionAutoMemoryUpdateResponse> {
  return {
    status: "refused",
    refusal: refuse("inspector", "memory-unavailable", detail),
  };
}
