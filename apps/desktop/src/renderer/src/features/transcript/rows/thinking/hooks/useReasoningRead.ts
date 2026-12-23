// The read a reasoning row makes on demand, and the state it holds.
// It is issued only when a reader asks: one call per rendered reasoning row would put a call on
// every row in a scrolled window. `callDaemon` answers `served` or `refused`; the hook holds
// either, so a refusal can be shown and asked again, and sends a refusal's cause to the window's
// diagnostic capture, since the row's line names none.

import { useCallback, useState } from "react";

import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { EventCursor } from "@ai-sidekicks/contracts/session/id";
import type {
  ReasoningEntry,
  TranscriptReasoningReadResponse,
} from "@ai-sidekicks/contracts/transcript/operations";
import type { RunId } from "@ai-sidekicks/contracts/run/id";
import { type ReasoningReading } from "../reasoning-reading.js";

/** The reading a row holds, and the call that advances it. */
export interface ReasoningRead {
  readonly reading: ReasoningReading;
  readonly expand: () => void;
}

/**
 * Hold one row's reasoning reading.
 *
 * `not-asked` until a reader presses the control; a press while a read is in flight is a no-op.
 * A refusal is retryable (its causes include a briefly down transport) and a settled read is not
 * (the answer is on screen and the row holds no continuation cursor). The read runs in a scope
 * keyed on `(bridge, runId)`, so a transport replacement or a row re-addressed at another run
 * drops the outstanding reply, including `callDaemon`'s `read-abandoned` refusal, which is not
 * a failure to offer a retry for.
 */
export function useReasoningRead(runId: RunId | undefined, rowId?: string): ReasoningRead {
  const bridge = usePlatformBridge();
  const [reading, setReading] = useState<ReasoningReading>({ status: "not-asked" });
  const readScope = useReadScope(bridge, runId);

  const expand = useCallback(() => {
    // Lists the two refusing states so a new reading arm is retryable by default, not inert.
    if (runId === undefined || reading.status === "reading" || reading.status === "read") {
      return;
    }
    // Opened after the guard: a dropped press must not end the read already in flight.
    const round = readScope.openRound();
    setReading({ status: "reading" });
    const read = async (): Promise<void> => {
      const entries: ReasoningEntry[] = [];
      let afterCursor: EventCursor | undefined;
      for (;;) {
        const reply: DaemonReply<TranscriptReasoningReadResponse> = await callDaemon(
          bridge,
          "transcript.reasoning.read",
          { runId, ...(afterCursor === undefined ? {} : { afterCursor }) },
          { signal: round.signal },
        );
        if (round.signal.aborted) return;
        if (reply.status === "refused") {
          round.settle(() => {
            recordRejectedRequest(REASONING_READ_SOURCE, "reasoning-not-read", reply.refusal);
            setReading({ status: "refused", refusal: reply.refusal });
          });
          return;
        }
        const response = reply.value;
        if (response.availability === "unavailable") {
          round.settle(() => setReading({ status: "read", response }));
          return;
        }
        for (const entry of response.reasoningEntries) {
          if (rowId === undefined || entry.rowId === rowId) entries.push(entry);
        }
        if (!response.hasMore) {
          round.settle(() =>
            setReading({
              status: "read",
              response: { availability: "available", reasoningEntries: entries, hasMore: false },
            }),
          );
          return;
        }
        afterCursor = response.nextCursor;
      }
    };
    void read();
  }, [bridge, readScope, reading.status, runId, rowId]);

  return { reading, expand };
}

// The subsystem a refused reasoning read is recorded under.
const REASONING_READ_SOURCE = "transcript/reasoning";
