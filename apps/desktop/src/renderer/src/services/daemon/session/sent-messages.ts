import type { EventCursor } from "@ai-sidekicks/contracts/session/id";
import { USER_MESSAGE_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/operations";
import { readWireString } from "#renderer/lib/wire/strings.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** A sent message or its short rewind label, with its position in the session. */
export interface SentMessage {
  readonly cursor: EventCursor;
  readonly text: string;
}

/** Walk transcript pages until one contains a matching message, in the direction requested. */
export async function readSentMessages(
  bridge: PlatformBridge,
  sessionId: string,
  from: EventCursor | undefined,
  signal: AbortSignal,
  options: {
    readonly direction: "older" | "newer";
    readonly field: "firstWords" | "message";
    readonly query?: string;
  },
): Promise<
  DaemonReply<{
    readonly messages: readonly SentMessage[];
    readonly next: EventCursor | undefined;
  }>
> {
  const older = options.direction === "older";
  const query = options.query?.toLowerCase() ?? "";
  let cursor = from;
  for (;;) {
    const reply = await callDaemon(
      bridge,
      "transcript.read",
      {
        sessionId: heldIdAsWireId(sessionId),
        ...(cursor === undefined ? {} : older ? { beforeCursor: cursor } : { afterCursor: cursor }),
      },
      { signal },
    );
    if (reply.status === "refused") return reply;
    const page = reply.value;
    const messages: SentMessage[] = [];
    for (const row of page.entries) {
      if (
        row.kind === "rollbackBoundary" ||
        row.type !== USER_MESSAGE_EVENT_TYPE ||
        (row.kind === "run" && row.superseded !== undefined) ||
        row.payload["planMessage"] !== undefined
      ) {
        continue;
      }
      const text =
        readWireString(row.payload[options.field]) ??
        (options.field === "firstWords" ? readWireString(row.payload["message"]) : undefined);
      if (text && (!query || text.toLowerCase().includes(query))) {
        messages.push({ cursor: row.cursor, text });
      }
    }
    cursor = page.hasMore ? page.nextCursor : undefined;
    if (messages.length || cursor === undefined || signal.aborted) {
      if (older) messages.reverse();
      return { status: "served", value: { messages, next: cursor } };
    }
  }
}
