import type { EventCursor, SessionId } from "@ai-sidekicks/contracts/session/id";
import { USER_MESSAGE_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/operations";
import { readWireString } from "#renderer/lib/wire/strings.js";
import {
  callDaemon,
  type DaemonReply,
  unwrapDaemonReply,
} from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** A sent message or its short rewind label, with its position in the session. */
export interface SentMessage {
  readonly cursor: EventCursor;
  readonly text: string;
}

/** Walk transcript pages until one contains a matching message, in the direction requested. */
export async function readSentMessages(
  bridge: PlatformBridge,
  session: SessionStore,
  from: EventCursor | { readonly next: EventCursor } | undefined,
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
  // No bound reads forward from the oldest row. A backward walk instead starts at the
  // live stream head, even when the viewport is detached. A returned next cursor already
  // precedes the previous page, whereas a step must skip its own inclusive starting row.
  let cursor = typeof from === "object" ? from.next : from;
  if (older) {
    cursor ??= session.snapshot().streamAfterCursor;
    if (cursor === undefined) return { status: "served", value: { messages: [], next: undefined } };
  }
  for (;;) {
    const reply = await callDaemon(
      bridge,
      "transcript.read",
      {
        sessionId: heldIdAsWireId<SessionId>(session.sessionId),
        ...(cursor === undefined ? {} : older ? { beforeCursor: cursor } : { afterCursor: cursor }),
      },
      { signal },
    );
    if (reply.status === "refused") return reply;
    const page = reply.value;
    const messages: SentMessage[] = [];
    for (const row of page.entries) {
      if (
        row.cursor === from ||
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

/** All ask labels in transcript order, keeping only the first words and exact cursors.
 * Read backward from a fixed tail so later arrivals cannot keep a walk running. */
export async function readAskLabels(
  bridge: PlatformBridge,
  session: SessionStore,
  signal: AbortSignal,
): Promise<readonly SentMessage[]> {
  const messages: SentMessage[] = [];
  let before: EventCursor | undefined;
  do {
    const page = unwrapDaemonReply(
      await readSentMessages(
        bridge,
        session,
        before === undefined ? undefined : { next: before },
        signal,
        { direction: "older", field: "firstWords" },
      ),
    );
    for (const message of page.messages) messages.push(message);
    before = page.next;
  } while (before !== undefined);
  return messages.reverse();
}
