import type { EventCursor } from "@ai-sidekicks/contracts/session/id";
import { USER_MESSAGE_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/operations";
import { readWireString } from "#renderer/lib/wire/strings.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** A choice keeps only the words the daemon named it by and the position it will restore. */
export interface RewindMessage {
  readonly cursor: EventCursor;
  readonly firstWords: string;
}

/** Read back to the next page with a person's own message. Keep no transcript bodies. */
export async function readRewindMessages(
  bridge: PlatformBridge,
  sessionId: string,
  before: EventCursor | undefined,
  signal: AbortSignal,
): Promise<
  DaemonReply<{
    readonly messages: readonly RewindMessage[];
    readonly earlier: EventCursor | undefined;
  }>
> {
  let beforeCursor = before;
  for (;;) {
    const reply = await callDaemon(
      bridge,
      "transcript.read",
      {
        sessionId: heldIdAsWireId(sessionId),
        ...(beforeCursor === undefined ? {} : { beforeCursor }),
      },
      { signal },
    );
    if (reply.status === "refused") {
      return reply;
    }
    const page = reply.value;
    const messages: RewindMessage[] = [];
    for (const row of page.entries) {
      if (
        row.kind === "rollbackBoundary" ||
        row.type !== USER_MESSAGE_EVENT_TYPE ||
        (row.kind === "run" && row.superseded !== undefined) ||
        row.payload["planMessage"] !== undefined
      ) {
        continue;
      }
      const firstWords = readWireString(row.payload["firstWords"]);
      if (firstWords !== undefined) {
        messages.push({ cursor: row.cursor, firstWords });
      }
    }
    beforeCursor = page.hasMore ? page.nextCursor : undefined;
    if (messages.length > 0 || beforeCursor === undefined) {
      return { status: "served", value: { messages: messages.reverse(), earlier: beforeCursor } };
    }
  }
}
