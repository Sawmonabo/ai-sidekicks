// The fixture's session stream catches up and then follows live, in bounded contract frames.

import { describe, expect, it } from "vitest";

import { STREAM_FRAME_MAX_CHANGES } from "@ai-sidekicks/contracts/jsonrpc/streaming";
import {
  SESSION_EVENT_CURSOR_UNRESOLVABLE_CODE,
  type EventCursor,
} from "@ai-sidekicks/contracts/session/id";
import {
  validateSessionStreamFrame,
  type SessionStreamFrame,
} from "@ai-sidekicks/contracts/session/methods";

import {
  createFixture,
  lastScriptedBeatMs,
  subscribeToSessionStream,
} from "#test/helpers/fixture/bridge.js";
import type { Scenario, ScenarioBeat } from "#fixtures/scenario.js";
import { CONCURRENT_STREAMING_SCENARIO } from "#fixtures/scenarios/concurrent-streaming.js";
import { appendTranscriptChange } from "#renderer/store/session/apply/streamed-rows.js";
import type { ProjectedSessionEvent } from "#renderer/store/session/entities/vocabulary.js";
import { callDaemon, unwrapDaemonReply } from "../reply.js";
import { readSessionStreamFrame } from "../session/event/payload.js";
import { readSessionId } from "../wire/identifiers.js";
import type { DaemonSubscriptionEnd } from "#shared/daemon/forwarding.js";
import { SESSION_EVENT_STREAM } from "#shared/daemon/streams.js";
import { crossMacrotaskBoundary } from "#test/helpers/macrotask-boundary.js";

/** Past the concurrent-streaming script's last beat, read off the script so it cannot go stale. */
const PAST_EVERY_BEAT_MS = lastScriptedBeatMs(CONCURRENT_STREAMING_SCENARIO) + 100;

describe("fixture bridge — the whole-session stream is catch up, then follow", () => {
  /** A reply on the catch-up side and more replies and tool results still to come. */
  const MID_SCRIPT_MS = 1_500;

  it("catches up and follows with the same text a later transcript read returns", async () => {
    const fixture = createFixture();

    fixture.engine.advance(MID_SCRIPT_MS);
    const elapsed = fixture.engine.progress.deliveredBeatCount;
    expect(elapsed).toBeGreaterThan(0);
    expect(elapsed).toBeLessThan(CONCURRENT_STREAMING_SCENARIO.beats.length);

    const received = subscribeToSessionStream(fixture);
    expect(received.events()).toHaveLength(elapsed);

    fixture.engine.advance(PAST_EVERY_BEAT_MS);

    // Contiguous from the first log position; a subscriber handed only the tail would read every
    // position it missed as a gap.
    expect(received.events().map((envelope) => envelope.sequence)).toStrictEqual(
      CONCURRENT_STREAMING_SCENARIO.beats.map((beat) => beat.event.sequence),
    );

    const rows: ProjectedSessionEvent[] = [];
    for (const frame of received.frames) {
      for (const event of readSessionStreamFrame(frame, [], undefined).events) {
        appendTranscriptChange(rows, event);
      }
    }
    const sessionId =
      readSessionId(fixture.engine.scenario.sessionId) ?? expect.fail("no session id");
    const { entries } = unwrapDaemonReply(
      await callDaemon(fixture.bridge, "transcript.read", { sessionId }),
    );
    const stored = CONCURRENT_STREAMING_SCENARIO.beats.map((beat) => beat.storedBody);
    expect(
      rows.map(({ content }) =>
        content?.status === "available" ? content.body.slice(0) : undefined,
      ),
    ).toStrictEqual(stored);
    expect(
      entries.map(({ content }) => (content.status === "available" ? content.body : undefined)),
    ).toStrictEqual(stored);
  });
});

describe("fixture bridge — the whole-session stream arrives in frames", () => {
  /** One more beat than a frame carries, so a catch-up of them cannot fit in one. */
  const LONG_LOG_BEAT_COUNT = STREAM_FRAME_MAX_CHANGES + 1;

  /** The concurrent-streaming session, playing a log of registered beats all at time zero. */
  function scenarioWithLongLog(): Scenario {
    const beats: ScenarioBeat[] = Array.from({ length: LONG_LOG_BEAT_COUNT }, (_, index) => ({
      atMs: 0,
      event: {
        id: `019b79ee-0280-7ea1-8110-${String(index).padStart(12, "0")}`,
        sessionId: CONCURRENT_STREAMING_SCENARIO.sessionId,
        sequence: index + 1,
        cursor: `cursor-at-${String(index + 1)}`,
        kind: "agent.run.starting",
        occurredAt: "2026-01-01T14:20:00.500Z",
      },
    }));
    return { ...CONCURRENT_STREAMING_SCENARIO, id: "long-log-framing-probe", beats };
  }

  it("catches up on a log longer than one frame as several frames the contract admits", () => {
    const fixture = createFixture(scenarioWithLongLog());
    fixture.engine.advance(1);

    const received = subscribeToSessionStream(fixture);

    // More than one frame, each the registered shape carrying changes, never the far-behind mark,
    // and together the whole log in order.
    expect(received.frames.length).toBeGreaterThan(1);
    for (const frame of received.frames) {
      expect(validateSessionStreamFrame(frame)).toBe(true);
      expect(frame.kind).toBe("changes");
    }
    expect(received.events().map((envelope) => envelope.sequence)).toStrictEqual(
      Array.from({ length: LONG_LOG_BEAT_COUNT }, (_, index) => index + 1),
    );
  });
});

it("replays from the cursor the fixture read carries and refuses an unknown position", async () => {
  const fixture = createFixture();
  const sessionId =
    readSessionId(fixture.engine.scenario.sessionId) ?? expect.fail("no session id");
  fixture.engine.advance(PAST_EVERY_BEAT_MS);
  const { transcriptCursors } = unwrapDaemonReply(
    await callDaemon(fixture.bridge, "session.read", { sessionId }),
  );

  async function after(afterCursor: EventCursor) {
    const sequences: number[] = [];
    const ends: DaemonSubscriptionEnd[] = [];
    const release = fixture.bridge.daemon.subscribe(
      SESSION_EVENT_STREAM,
      { sessionId, afterCursor },
      (payload: unknown) => {
        const frame = payload as SessionStreamFrame;
        if (frame.kind === "changes") {
          sequences.push(...frame.changes.map((change) => change.event.sequence));
        }
      },
      (end) => ends.push(end),
    );
    await crossMacrotaskBoundary();
    release();
    return { sequences, ends };
  }

  const fromStart = await after(transcriptCursors.earliest);
  expect(fromStart.ends).toEqual([]);
  expect(fromStart.sequences).toEqual(
    fixture.engine.scenario.beats.map((beat) => beat.event.sequence),
  );
  const refused = await after("cursor-the-log-never-held" as EventCursor);
  expect(refused.sequences).toEqual([]);
  expect(refused.ends).toMatchObject([
    { reason: "refused", refusal: { data: { type: SESSION_EVENT_CURSOR_UNRESOLVABLE_CODE } } },
  ]);
});
