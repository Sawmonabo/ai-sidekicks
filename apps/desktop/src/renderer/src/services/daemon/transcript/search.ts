import { encodeEventCursor } from "@ai-sidekicks/contracts/session/event-cursor";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { TranscriptSearchResponse } from "@ai-sidekicks/contracts/transcript/search";
import type { FindStepDirection } from "#renderer/lib/find.js";
import { numberFormatFor } from "#renderer/lib/intl-formatter-cache.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { callDaemon, type DaemonReply } from "../reply.js";
import { heldIdAsWireId } from "../wire/identifiers.js";

/** Count matching rows on one side of a position and return the nearest, excluding the position. */
export function searchTranscript(
  bridge: PlatformBridge,
  sessionId: string,
  query: string,
  direction: FindStepDirection,
  position: number | undefined,
  signal: AbortSignal,
): Promise<DaemonReply<TranscriptSearchResponse>> {
  const forward = direction === "next";
  return callDaemon(
    bridge,
    "transcript.search",
    {
      sessionId: heldIdAsWireId<SessionId>(sessionId),
      query,
      numberLocale: numberFormatFor("count").resolvedOptions().locale,
      order: forward ? "oldestFirst" : "newestFirst",
      limit: 1,
      ...(position === undefined
        ? {}
        : forward
          ? { afterCursor: encodeEventCursor(position) }
          : { beforeCursor: encodeEventCursor(position) }),
    },
    { signal },
  );
}
