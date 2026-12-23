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

/** The provider answers these sections only when they open. */
export type InspectorSection = "memory" | "hooks" | "rules";

/** Sections that can receive focus when the composer opens the Inspector. */
export type InspectorDestination = InspectorSection | "usage" | "context" | "status";

class InspectorRequests {
  readonly opened: Emitter<InspectorDestination> = new Emitter("inspector section");
  readonly changed: Emitter<void> = new Emitter<void>("auto memory");
  pending: InspectorDestination | undefined;

  public open(section: InspectorDestination): void {
    if (this.opened.hasSinks) this.opened.emit(section);
    else this.pending = section;
  }
}

const REQUESTS = new HeldValueKey<InspectorRequests>();

/** Keep a section request while the inspector chunk opens and share writes with slash commands. */
export function inspectorRequests(session: SessionStore): InspectorRequests {
  return session.heldValues.valueOf(REQUESTS, () => new InspectorRequests());
}

/** The switch and slash command flip the same pending value if the provider can change it. */
export async function toggleAutoMemory(
  bridge: PlatformBridge,
  sessionId: SessionId,
  memory: SessionAutoMemory,
  session?: SessionStore,
): Promise<DaemonReply<SessionAutoMemoryUpdateResponse>> {
  const { reading, enabledAtNextTurn } = memory;
  if (reading.state !== "read" || !reading.canChange) {
    const detail =
      reading.state === "listedAtNextStart"
        ? "Listed from the next message"
        : (reading.status ?? "Couldn't load auto memory");
    return { status: "refused", refusal: refuse("inspector", "memory-unavailable", detail) };
  }
  const reply = await callDaemon(bridge, "session.autoMemory.update", {
    sessionId,
    enabled: !(enabledAtNextTurn ?? reading.enabled),
  });
  if (reply.status === "served" && session !== undefined) inspectorRequests(session).changed.emit();
  return reply;
}
