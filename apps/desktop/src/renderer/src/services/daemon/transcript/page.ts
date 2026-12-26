// The `transcript.read` client: the page call, and its window read, backward or forward, as the
// app's own event log. The store's log is `ProjectedSessionEvent` and no feature reads a wire
// shape, so this is the second decode boundary after `session/event/payload.ts`.
//
// The app takes the daemon's stamps rather than projecting them: a row of a run carries its turn
// position, epoch and history markers onto the event as its run stamp, exactly as a stream change
// carries the stamp the daemon gave it, so a row read and a row streamed say the same thing. The
// row's body rides onto the event too, packed, so a reply read from history draws its text and
// the reply's string of it is let go with the reply. The decode is
// total: every member the log holds is required on the row except an optional `actor`, so no row
// is dropped. Whether more rows lie beyond the window is the reply's `hasMore`, never
// inferred from a short page. The facts of the runs the rows name ride with the page verbatim.

import type { RefusalCode } from "@ai-sidekicks/contracts/jsonrpc/refusal";
import type {
  TranscriptReadRequest,
  TranscriptReadResponse,
} from "@ai-sidekicks/contracts/transcript/operations";
import type { TranscriptReadRow, TranscriptRunStamp } from "@ai-sidekicks/contracts/transcript/row";

import { withEventFileRefs } from "../session/event/payload.js";
import { projectedContentOf } from "#renderer/store/session/entities/projected-content.js";
import type { ProjectedSessionEvent } from "#renderer/store/session/entities/vocabulary.js";
import type { TranscriptWindowPage } from "#renderer/store/session/transcript-window.js";
import { type PlatformBridge } from "../../platform/bridge.js";
import { callDaemon, type DaemonCallOptions, type DaemonReply } from "../reply.js";

/** No transcript row stands at the requested anchor. */
export const TRANSCRIPT_ROW_NOT_FOUND_CODE = "transcript.row.notFound" satisfies RefusalCode;

/**
 * One `transcript.read`, parsed, or the refusal standing in its place. Resolves `served` or
 * `refused` for every transport outcome and never rejects.
 */
export type TranscriptPageRead = (
  request: TranscriptReadRequest,
  options?: DaemonCallOptions,
) => Promise<DaemonReply<TranscriptReadResponse>>;

/** The `transcript.read` page call through one bridge. */
export function transcriptPageReadThroughDaemon(bridge: PlatformBridge): TranscriptPageRead {
  return (request, options) => callDaemon(bridge, "transcript.read", request, options);
}

/** Preserve the page's own file tokens and edge, including a cursor on a terminal page. */
export function readTranscriptPage(
  reply: Extract<DaemonReply<TranscriptReadResponse>, { status: "served" }>,
): TranscriptWindowPage {
  const response = reply.value;
  return {
    events: response.entries.map((row) =>
      withEventFileRefs(readTranscriptReadRowAsEvent(row), reply.fileRefs),
    ),
    edge: { cursor: response.nextCursor, hasMore: response.hasMore },
    runs: response.runs,
  };
}

/**
 * Reads one projected row back as the log entry it came from, at the cursor the row was stored
 * at, so a link naming the message by its cursor finds it. `type` becomes `kind` and
 * `timestamp` becomes `occurredAt`; `actor` carries to `actorId`, and its absence stays absence;
 * `content` is held packed.
 * `payload` is spread, not carried by reference, because the rollback arm's payload is a typed
 * event while the store's log holds a keyed record.
 */
export function readTranscriptReadRowAsEvent(row: TranscriptReadRow): ProjectedSessionEvent {
  const runStamp = runStampOf(row);
  return {
    id: row.id,
    sessionId: row.sessionId,
    sequence: row.sequence,
    cursor: row.cursor,
    kind: row.type,
    occurredAt: row.timestamp,
    ...(row.actor === undefined ? {} : { actorId: row.actor }),
    payload: { ...row.payload },
    ...(runStamp === undefined ? {} : { runStamp }),
    content: projectedContentOf(row.content),
    ...(row.childRunSummary === undefined ? {} : { childRunSummary: row.childRunSummary }),
  };
}

/** The run stamp a row of a run carries, or `undefined` on a general row, which names no run. */
function runStampOf(row: TranscriptReadRow): TranscriptRunStamp | undefined {
  if (row.kind === "general") {
    return undefined;
  }
  return {
    runId: row.runId,
    position: row.position,
    epoch: row.epoch,
    ...(row.superseded === undefined ? {} : { superseded: row.superseded }),
    ...(row.unseen === undefined ? {} : { unseen: row.unseen }),
  };
}
