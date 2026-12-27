// What a fixture subscriber is handed, and when. `daemon.subscribe` hands beats as they fall due on
// the frozen clock, only to a subscriber the seam says they reach and in the shape that
// subscription registers. `services/daemon/session/event/streams.ts` routes,
// `projection.fixture.ts` projects and `event/envelope.fixture.ts` composes. The whole-session
// stream is catch up, then follow, so a store opened mid-scenario does not read the next beat as a
// sequence gap, and one re-opened after a cursor catches up only past it; each change carries the
// run stamp `turn-attribution.fixture.ts` folds. `wire.fixture.ts` composes this function.
import { JsonRpcErrorCode } from "@ai-sidekicks/contracts/jsonrpc/error-code";
import type { HeldSessionDraft } from "@ai-sidekicks/contracts/session/draft";
import type { QueueItemSummary } from "@ai-sidekicks/contracts/run/queue";
import { encodeEventCursor } from "@ai-sidekicks/contracts/session/event-cursor";
import {
  SESSION_EVENT_CURSOR_UNRESOLVABLE_CODE,
  START_OF_LOG_POSITION,
} from "@ai-sidekicks/contracts/session/id";

import type { DaemonSubscriptionEnd } from "#shared/daemon/forwarding.js";
import { TURN_USAGE_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";

import { FixtureBridgeError } from "../refusal.fixture.js";
import { isWireRecord } from "#renderer/lib/wire/record.js";
import {
  projectRunStreamChange,
  type ScenarioRunStreamChange,
} from "../../run-streams/projection.fixture.js";
import { ScenarioEngine } from "../engine.fixture.js";
import { requestStampReaderFor } from "../scripted/reply.fixture.js";
import {
  composeScenarioEventEnvelope,
  composeScenarioSessionFrames,
  composeScenarioStreamFrames,
} from "../event/envelope.fixture.js";
import { sessionEventStreamFor, subscriptionDeliversEventKind } from "../session/event/streams.js";
import { subscribeToScenarioShells } from "./shells.fixture.js";
import { ScenarioTurnAttribution } from "./turn-attribution.fixture.js";

const START_OF_LOG_CURSOR = encodeEventCursor(START_OF_LOG_POSITION);

/** The draft a session holds before anyone saved one. */
const NO_HELD_DRAFT: HeldSessionDraft = { draft: { text: "", extras: {} }, revision: 0 };

/**
 * Deliver a scenario's beats to one subscriber, filtered by what it subscribed to.
 *
 * `services/daemon/session/event/streams.ts` owns which names are streams and what each carries;
 * this function does no routing of its own. `session.event.subscribe` streams the log, catch up,
 * then follow, in the frames `event/envelope.fixture.ts` composes; opened with an `afterCursor` it
 * catches up on what follows that change alone (on the whole log after the start-of-log cursor),
 * and one this playback never delivered ends the subscription refused, as the daemon refuses a
 * cursor it cannot resolve. A bare event-type name carries only itself, one envelope per beat. The
 * run streams, `agent.run.subscribe` and `agent.queueItem.subscribe`, send frames of registered
 * projections (`RunStateChangeEvent | AgentRunRolledBackEvent` and `QueueItemSummary`) built by
 * `projection.fixture.ts`, each at its beat's cursor, with no catch-up because they are live; the
 * envelope would teach subscribers a frame the live bridge cannot send. A beat the projection
 * cannot build throws, and `lib/emitter.ts` re-raises after every sink has run, so the authoring
 * error reaches whoever advanced the clock without silencing other subscribers. The presence
 * subscription is not an event feed: the fixture scripts no device, so it is accepted and never
 * delivers. The machine's notice streams deliver the frame the scenario opens them with, then the
 * notices its settled replies push, live, with no catch-up. The shell streams deliver the
 * scenario's scripted shells (`shells.fixture.ts`), the only frames here that carry bytes. The
 * draft stream delivers the empty draft at revision 0 on open, as the daemon does for a session no
 * one has typed in. The agent list, context and turn usage open on their scripted readings.
 */
export function subscribeToScenario(
  engine: ScenarioEngine,
  subscriptionName: string,
  request: unknown,
  deliver: (delivered: unknown, attachments?: readonly Uint8Array[]) => void,
  onEnded: ((end: DaemonSubscriptionEnd) => void) | undefined,
): Unsubscribe {
  // Only the whole-session stream catches up; the stream's `scope` from
  // `services/daemon/session/event/streams.ts` is that distinction, and the run streams and bare
  // event types are live.
  const stream = sessionEventStreamFor(subscriptionName);
  if (stream?.scope === "machine-presence") {
    return () => undefined;
  }
  if (stream?.scope === "session-draft") {
    deliver(NO_HELD_DRAFT);
    return () => undefined;
  }
  if (stream?.scope === "shell") {
    return subscribeToScenarioShells(engine, subscriptionName, request, deliver);
  }
  if (
    stream?.scope === "machine-notices" ||
    stream?.scope === "session-agents" ||
    stream?.scope === "session-context" ||
    subscriptionName === TURN_USAGE_STREAM
  ) {
    const unsubscribe = engine.subscribeToNotices(subscriptionName, deliver);
    for (const opening of engine.scenario.openingNotices ?? []) {
      if (opening.stream === subscriptionName && (opening.matches?.(request) ?? true)) {
        const payload = opening.payloadAtOpen(
          (...calls) => engine.answeredRequests(...calls),
          requestStampReaderFor(opening.stream),
        );
        deliver(payload);
      }
    }
    return unsubscribe;
  }
  if (stream?.scope === "whole-session") {
    const afterCursor = isWireRecord(request) ? request["afterCursor"] : undefined;
    // The start-of-log cursor, which a read hands out as `earliest`, names the position before
    // the first beat, so it catches up on the whole log as an absent cursor does.
    const isFromStart = afterCursor === undefined || afterCursor === START_OF_LOG_CURSOR;
    const caughtUp = engine.deliveredEvents();
    const resumeAt = isFromStart
      ? 0
      : caughtUp.findIndex((event) => event.cursor === afterCursor) + 1;
    if (resumeAt === 0 && !isFromStart) {
      queueMicrotask(() => {
        onEnded?.({
          reason: "refused",
          refusal: {
            code: JsonRpcErrorCode.DomainRefusal,
            message: "That cursor is not in this session's log.",
            data: { type: SESSION_EVENT_CURSOR_UNRESOLVABLE_CODE, category: "invalidArgument" },
          },
        });
      });
      return () => undefined;
    }
    // The catch-up is the first delivery, made before `subscribe` returns; it starts past the
    // cursor. Only the beats this stream delivers are folded for their run stamps, as the
    // daemon's stamper is fed, each run seeded from the delivered log on first sight.
    let skippedCount = resumeAt;
    let reportCatchUp = isWireRecord(request) && request["reportCatchUp"] === true;
    const attribution = new ScenarioTurnAttribution(() => engine.deliveredEvents());
    const release = engine.subscribe(
      (events) => {
        const following = events.slice(skippedCount).map((event) => {
          const runStamp = attribution.attribute(event);
          return runStamp === undefined ? event : { ...event, runStamp };
        });
        skippedCount = 0;
        const frames = composeScenarioSessionFrames(following);
        for (const frame of frames) {
          if (reportCatchUp && frame === frames.at(-1)) {
            reportCatchUp = false;
            deliver({ ...frame, kind: "caughtUp" });
          } else deliver(frame);
        }
      },
      { catchUp: true },
    );
    if (reportCatchUp) {
      reportCatchUp = false;
      deliver({ kind: "caughtUp", changes: [] });
    }
    return release;
  }
  return engine.subscribe((events) => {
    // One batch of beats is one run of frames on a run stream, as the daemon coalesces them.
    const runStreamChanges: ScenarioRunStreamChange[] = [];
    for (const event of events) {
      if (!subscriptionDeliversEventKind(subscriptionName, event.kind)) {
        continue;
      }
      // The queue payload projects the queue row, whose stand-in is the reply the scenario
      // scripts for that read. Resolved per beat, so a replaced scenario is read afresh.
      const projection = projectRunStreamChange(subscriptionName, event, (queueItemId) =>
        scriptedQueueRowFor(engine, event.sessionId, queueItemId),
      );
      if (projection === undefined) {
        deliver(composeScenarioEventEnvelope(event));
        continue;
      }
      if (projection.status === "unprojectable") {
        throw new FixtureBridgeError(subscriptionName, "beat-unprojectable", projection.detail);
      }
      runStreamChanges.push(projection.change);
    }
    for (const frame of composeScenarioStreamFrames(runStreamChanges)) {
      deliver(frame);
    }
  });
}

/** The registered read whose reply carries the queue rows, `AgentQueueItemListResponse`. */
const RUN_QUEUE_ROW_READ = "agent.queueItem.list";

/**
 * The row for one queue item in the scenario's scripted queue read of the session, or `undefined`
 * when the scenario scripts no such read, refuses it, or its rows do not include this item. A
 * computed read is asked as a call to it is, with the session's request, but takes no ordinal, so
 * a later call's answer does not depend on how many queue beats came first.
 */
function scriptedQueueRowFor(
  engine: ScenarioEngine,
  sessionId: string,
  queueItemId: string,
): QueueItemSummary | undefined {
  const reply = engine.replyFor(RUN_QUEUE_ROW_READ);
  if (reply === undefined || reply.refusal !== undefined) {
    return undefined;
  }
  const read =
    reply.resultFor === undefined
      ? reply.result
      : reply.resultFor(
          { sessionId },
          engine.clock.now(),
          engine.readNextComputedReplyOrdinal(RUN_QUEUE_ROW_READ),
          (...answeredCalls) => engine.answeredRequests(...answeredCalls),
          requestStampReaderFor(RUN_QUEUE_ROW_READ),
        );
  return read?.items.find((row) => row.id === queueItemId);
}
