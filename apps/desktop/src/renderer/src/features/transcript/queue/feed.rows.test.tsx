// What the feed does with the rows themselves: one cancel, one retry in the row's own words, a
// retry the prompt hook blocks again handed back with the window's note, the order the list is
// kept in, a move and an edit, a sent message's row from the press to the agent taking it, a
// send that failed or settled never drawn as waiting again, and a held compaction's row as the
// mounted feed draws it.

import { useEffect } from "react";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, onTestFinished, vi } from "vitest";

import { encodeEventCursor } from "@ai-sidekicks/contracts/session/event-cursor";
import { USER_MESSAGE_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/operations";

import { EMPTY_SESSION_SCENARIO } from "#fixtures/scenarios/empty-session.js";
import { RUN_QUEUE_EVENT_STREAM } from "#shared/daemon/streams.js";
import { bridgeWrapper } from "#test/helpers/app/frame-fixtures.js";
import { withDaemonCall, withDaemonSubscribe } from "#test/helpers/fixture/bridge.js";
import { settleScheduledRead } from "#test/helpers/scheduled-read.js";
import { settle } from "#test/helpers/settle.js";
import { spiedAnnouncer } from "#test/helpers/spied-announcer.js";
import type {
  QueueItemId,
  QueueItemNotDeliveredReason,
  QueueItemSummary,
} from "@ai-sidekicks/contracts/run/queue";

import { FadingNote } from "#renderer/components/FadingNote/FadingNote.js";
import { HOVER_LABEL_TEXT_ATTRIBUTE } from "#renderer/components/HoverLabel/HoverLabel.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import type { Clock } from "#renderer/lib/clock.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { createFixtureBridge } from "#renderer/services/platform/bridge.fixture.js";
import type { DraftHandBack } from "#renderer/store/session/composer-requests.js";
import type { ProjectedSessionEvent } from "#renderer/store/session/entities/vocabulary.js";
import { SentMessages } from "#renderer/store/session/sent-messages.js";
import { SessionStore } from "#renderer/store/session/store.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { WindowStore } from "#renderer/store/window/store.js";
import { renderFeed } from "../feed/components/TranscriptFeed.test-support.js";
import { prepareTranscriptRow } from "../rows/preparation.js";
import { TranscriptRow, drawsTranscriptRowBody } from "../rows/TranscriptRow.js";
import { openSessionStoreWithSystemMessage } from "../runs/groups.logs.test-support.js";
import { SEND_FAILED_ROW_TYPE } from "../system-messages/kinds.js";
import { withLaidOutViewport } from "../viewport/controller.test-support.js";
import { useQueueFeed } from "./feed.js";
import { useWaitingRows } from "./hooks/useWaitingRows.js";
import { reorderedQueueItemIds } from "./order.js";
import {
  SentMessagePlacement,
  type PlacedLog,
  type PlacedQueue,
  type WaitingRow,
} from "./placement.js";
import type { QueueCalls, QueueFeed } from "./reading.js";
import {
  QUEUE_ITEM_A,
  QUEUE_ITEM_B,
  QUEUE_ITEM_ID,
  QUEUED_ROW,
  QueueFeedProbe,
  SESSION_ID,
  openFeed,
  queueFeedBridge,
  queueRow,
} from "./feed.test-support.js";

describe("a queued item is canceled once", () => {
  it("deduplicates one row without blocking another and releases the cancel on settlement", async () => {
    const { latest, canceledItemIds } = await openFeed([
      queueRow(QUEUE_ITEM_A, "queued", AT, 0),
      queueRow(QUEUE_ITEM_B, "queued", AT, 1),
    ]);
    let firstCancel: Promise<void> | undefined;
    act(() => {
      firstCancel = latest().cancelItem(QUEUE_ITEM_A);
      void latest().cancelItem(QUEUE_ITEM_A);
      void latest().cancelItem(QUEUE_ITEM_B);
    });
    expect(canceledItemIds).toStrictEqual([QUEUE_ITEM_A, QUEUE_ITEM_B]);

    await act(async () => {
      await firstCancel;
    });
    await act(async () => {
      await latest().cancelItem(QUEUE_ITEM_A);
    });
    expect(canceledItemIds).toStrictEqual([QUEUE_ITEM_A, QUEUE_ITEM_B, QUEUE_ITEM_A]);
  });
});

describe("a not-delivered item is retried once", () => {
  // Mutations: a fresh key per press queues the message twice; leaving out the replaced id sends a
  // new message beside the failed one, which stays not delivered.
  it("replaces the row's message in its own words, keyed by its id, for two presses", async () => {
    const failed = queueRow(QUEUE_ITEM_ID, "notDelivered", "2026-09-02T09:00:00.000Z");
    const { latest, retryRequests } = await openFeed([failed]);
    act(() => {
      void latest().retryItem(QUEUE_ITEM_ID);
      void latest().retryItem(QUEUE_ITEM_ID);
    });
    expect(retryRequests).toStrictEqual([
      {
        sessionId: SESSION_ID,
        clientIdempotencyKey: QUEUE_ITEM_ID,
        content: "Also run the linter",
        replacesQueueItemId: QUEUE_ITEM_ID,
      },
    ]);
  });
});

describe("a retry the person's prompt hook blocks again", () => {
  it("returns the words to the draft and cancels the replacement if the hook blocks it again", async () => {
    const { bridge, clock, queueCalls, deliver, canceledItemIds } = queueFeedBridge([
      blockedRow(QUEUE_ITEM_A),
    ]);
    const calls: QueueCalls = {
      ...queueCalls,
      retry: async () => ({
        state: "queued",
        queueItemId: QUEUE_ITEM_B as QueueItemId,
        createdAt: AT,
      }),
    };
    const sessionStore = new SessionStore({ sessionId: SESSION_ID });
    const handBacks: DraftHandBack[] = [];
    sessionStore.composerRequests.serve({
      returnToDraft: async (handBack) => {
        handBacks.push(handBack);
        return undefined;
      },
      beginEdit: () => undefined,
      sendNow: async () => undefined,
    });
    const frameStore = new WindowStore();
    frameStore.setWindowFocused(true);
    let held: QueueFeed | undefined;
    const announcer = spiedAnnouncer(clock);
    const Wrapper = bridgeWrapper(bridge, clock);
    render(
      <Wrapper>
        <LiveAnnouncerProvider announcer={announcer.announcer}>
          <BlockedRetryProbe
            bridge={bridge}
            clock={clock}
            queueCalls={calls}
            sessionStore={sessionStore}
            frameStore={frameStore}
            onFeed={(feed) => (held = feed)}
          />
        </LiveAnnouncerProvider>
      </Wrapper>,
    );
    await settleScheduledRead(clock);
    await act(async () => {
      await held?.retryItem(QUEUE_ITEM_A);
    });
    act(() => {
      deliver(blockedRow(QUEUE_ITEM_B));
    });

    expect(handBacks).toStrictEqual([{ words: "Also run the linter" }]);
    expect(canceledItemIds).toStrictEqual([QUEUE_ITEM_B]);
    const noteWords = `Blocked by hook · ${HOOK_WORDS}`;
    // The live region says the words too, so the note is read by its own element.
    const onNote = { selector: ".meridian-fading-note" };
    expect(screen.getByText(noteWords, onNote)).not.toBeNull();
    expect(announcer.spokenOn("polite")).toStrictEqual([noteWords]);
  });
});

describe("the ordering rule holds through the hook", () => {
  it("keeps the newer state per row when the live tail beats the snapshot", async () => {
    const tailOnlyId = "3c4d5e6f-7081-4293-84a5-b6c7d8e9f001";
    const { bridge, clock, queueCalls, deliver } = queueFeedBridge([
      queueRow(QUEUE_ITEM_A, "canceled", "2026-09-02T09:00:03.000Z", 2),
      queueRow(QUEUE_ITEM_B, "queued", "2026-09-02T09:00:01.000Z", 1),
    ]);
    let held: QueueFeed | undefined;
    render(
      <QueueFeedProbe
        bridge={bridge}
        sessionId={SESSION_ID}
        queueCalls={queueCalls}
        onFeed={(feed) => (held = feed)}
      />,
      { wrapper: bridgeWrapper(bridge, clock) },
    );
    act(() => {
      deliver(queueRow(QUEUE_ITEM_A, "queued", "2026-09-02T09:00:02.000Z", 2));
      deliver(queueRow(QUEUE_ITEM_B, "admitted", "2026-09-02T09:00:02.000Z", 1));
      deliver(queueRow(tailOnlyId, "queued", "2026-09-02T09:00:02.000Z", 0));
    });
    await settleScheduledRead(clock);
    expect(held?.items.map(({ id, state }) => [id, state])).toStrictEqual([
      [tailOnlyId, "queued"],
      [QUEUE_ITEM_B, "admitted"],
      [QUEUE_ITEM_A, "canceled"],
    ]);
  });
});

describe("a sent message is a row from the press", () => {
  it("waits outlined at the tail before the service answers, and settles under its key", () => {
    // Mutations: a row drawn only once the log holds the message is missing at the press; a row
    // keyed by the log's event id mounts a second time when the service has it; a waiting row
    // placed by its log position stands above the agent's newer rows.
    const placement = new SentMessagePlacement(SESSION_ID);
    const sentMessages = new SentMessages();
    const sendKey = "send-1";
    const opened = loggedEvent("e1", 1, "session.created", {});
    sentMessages.press({
      key: sendKey,
      content: "Also run the linter",
      sentAt: "2026-09-02T09:00:00.000Z",
    });

    const atPress = placement.place([opened], sentMessages.snapshot(), queueOf([]), true);
    expect(drawnIds(atPress)).toStrictEqual(["e1", sendKey]);
    expect(atPress.waitingRowByKey.get(sendKey)).toStrictEqual({
      queueItemId: undefined,
      item: undefined,
    });
    const pressedRow = atPress.waitingEvents[0];
    expect(pressedRow?.kind).toBe(USER_MESSAGE_EVENT_TYPE);

    // The service has it, and the agent writes above it while it waits.
    sentMessages.settle(sendKey, QUEUE_ITEM_ID);
    const sent = loggedEvent("e2", 2, USER_MESSAGE_EVENT_TYPE, {
      queueItemId: QUEUE_ITEM_ID,
      message: "Also run the linter",
    });
    const agentOutput = loggedEvent("e3", 3, "agent.output.delta", {});
    const waiting = placement.place(
      [opened, sent, agentOutput],
      sentMessages.snapshot(),
      queueOf([QUEUED_ROW]),
      true,
    );
    expect(drawnIds(waiting)).toStrictEqual(["e1", "e3", sendKey]);
    expect(waiting.waitingRowByKey.get(sendKey)).toStrictEqual({
      queueItemId: QUEUE_ITEM_ID,
      item: QUEUED_ROW,
    });

    // Taken: it stands where the agent took it, no longer waiting, under the same key.
    const admitted = loggedEvent("e4", 4, "agent.queueItem.admitted", {
      queueItemId: QUEUE_ITEM_ID,
    });
    const taken = placement.place(
      [opened, sent, agentOutput, admitted],
      sentMessages.snapshot(),
      queueOf([queueRow(QUEUE_ITEM_ID, "admitted", "2026-09-02T09:00:03.000Z")]),
      true,
    );
    expect(drawnIds(taken)).toStrictEqual(["e1", "e3", sendKey, "e4"]);
    expect(taken.waitingRowByKey.size).toBe(0);
  });
});

describe("a waiting row moves and is edited in its place", () => {
  it("sends the queue's whole new order, and an edit keeps the row's key and place", async () => {
    // Mutations: a move that names only the rows drawn is refused by the service; an edit drawn
    // under its new item's id mounts a second row; an edit sorted as a fresh send drops to the end.
    const third = "3c4d5e6f-7081-4293-a4b5-b6c7d8e9f0a1";
    const queued = [
      queueRow(QUEUE_ITEM_A, "queued", "2026-09-02T09:00:01.000Z", 0),
      queueRow(QUEUE_ITEM_B, "queued", "2026-09-02T09:00:01.000Z", 1),
      queueRow(third, "queued", "2026-09-02T09:00:01.000Z", 2),
    ];
    const { latest, reorderRequests } = await openFeed(queued);
    await act(async () => {
      await latest().reorderItems(
        reorderedQueueItemIds(latest().items, third, { before: QUEUE_ITEM_A }),
      );
    });
    expect(reorderRequests).toStrictEqual([
      { sessionId: SESSION_ID, queueItemIds: [third, QUEUE_ITEM_A, QUEUE_ITEM_B] },
    ]);

    const placement = new SentMessagePlacement(SESSION_ID);
    const sentMessages = new SentMessages();
    const rowKey = "send-1";
    sentMessages.press({ key: rowKey, content: "Also run the linter", sentAt: AT });
    sentMessages.settle(rowKey, QUEUE_ITEM_A);
    sentMessages.edit(rowKey, "Run the linter first", AT, QUEUE_ITEM_A);
    const editing = placement.place([], sentMessages.snapshot(), queueOf(queued.slice(0, 2)), true);
    expect(drawnIds(editing)).toStrictEqual([rowKey, QUEUE_ITEM_B]);
    expect(editing.waitingEvents[0]?.payload).toStrictEqual({ message: "Run the linter first" });

    // The service answers with the item that replaced it, which takes the old one's place.
    const replacement = "4d5e6f70-8192-43a4-b5c6-c7d8e9f0a1b2";
    sentMessages.settle(rowKey, replacement);
    const replaced = placement.place(
      [],
      sentMessages.snapshot(),
      queueOf([
        queueRow(QUEUE_ITEM_A, "superseded", "2026-09-02T09:00:02.000Z", 0),
        queueRow(replacement, "queued", "2026-09-02T09:00:02.000Z", 0),
        queued[1] ?? QUEUED_ROW,
      ]),
      true,
    );
    expect(drawnIds(replaced)).toStrictEqual([rowKey, QUEUE_ITEM_B]);
    expect(replaced.waitingRowByKey.get(rowKey)?.queueItemId).toBe(replacement);
  });
});

describe("one row per message", () => {
  it("draws the log's message under the send's key before the service answers", () => {
    // Mutation: a log row the reply has not tied to the send draws beside the waiting row.
    const placement = new SentMessagePlacement(SESSION_ID);
    const sentMessages = new SentMessages();
    const sendKey = "send-1";
    sentMessages.press({ key: sendKey, content: "Also run the linter", sentAt: AT });
    const sent = loggedEvent("e1", 1, USER_MESSAGE_EVENT_TYPE, {
      queueItemId: QUEUE_ITEM_ID,
      message: "Also run the linter",
    });
    const placed = placement.place([sent], sentMessages.snapshot(), queueOf([QUEUED_ROW]), true);
    expect(drawnIds(placed)).toStrictEqual([sendKey]);
    expect(placed.waitingRowByKey.get(sendKey)?.queueItemId).toBe(QUEUE_ITEM_ID);
  });
});

describe("a send that failed or settled never draws as a waiting message again", () => {
  it("draws only the failed line for a failed send, and no waiting row once a settled one's events go", () => {
    // Mutations: the failed line taking the event the send's waiting row was drawn as draws the
    // message as delivered; a settled send with no queue state to read is drawn at the tail again
    // once the store's window lets its events go.
    const placement = new SentMessagePlacement(SESSION_ID);
    const sentMessages = new SentMessages();
    const opened = loggedEvent("e1", 1, "session.created", {});
    sentMessages.press({ key: "send-1", content: "Also run the linter", sentAt: AT });
    // A pass between the press and the failure, which draws the send as waiting.
    placement.place([opened], sentMessages.snapshot(), queueOf([]), true);
    sentMessages.fail({
      key: "send-1",
      label: "Send failed · Not connected",
      failedAt: AT,
      afterEventId: "e1",
    });
    const failed = placement.place([opened], sentMessages.snapshot(), queueOf([]), true);
    expect([...failed.events, ...failed.waitingEvents].map((event) => event.kind)).toStrictEqual([
      "session.created",
      SEND_FAILED_ROW_TYPE,
    ]);
    expect(drawnIds(failed)).toStrictEqual(["e1", "send-1"]);
    expect(failed.events[1]?.payload).toStrictEqual({ label: "Send failed · Not connected" });

    // A second send the agent takes, whose item the queue reading never reads.
    sentMessages.press({ key: "send-2", content: "Then the tests", sentAt: AT });
    sentMessages.settle("send-2", QUEUE_ITEM_ID);
    const sent = loggedEvent("e2", 2, USER_MESSAGE_EVENT_TYPE, {
      queueItemId: QUEUE_ITEM_ID,
      message: "Then the tests",
    });
    const admitted = loggedEvent("e3", 3, "agent.queueItem.admitted", {
      queueItemId: QUEUE_ITEM_ID,
    });
    const taken = placement.place(
      [opened, sent, admitted],
      sentMessages.snapshot(),
      queueOf([]),
      true,
    );
    expect(taken.waitingRowByKey.size).toBe(0);
    sentMessages.noteReported(taken.reportedKeys);
    // The store's window lets the turn's events go.
    const later = loggedEvent("e9", 9, "agent.output.delta", {});
    const released = placement.place([later], sentMessages.snapshot(), queueOf([]), true);
    expect(drawnIds(released)).toStrictEqual(["e9"]);
    expect(released.releasableKeys).toStrictEqual(new Set(["send-2"]));
  });
});

describe("a held compaction waits as the person's own row", () => {
  it("draws /compact outlined with its acts, Queued out of reach, each failure's reason, Retry, until taken", async () => {
    // Mutations: a placement that draws only messages draws no row for the compaction; `Queued`
    // drawn whatever the service's reach; `Edit` on a row with no words of its own; a reason line
    // read for messages alone draws nothing under a timed-out row or a compaction that did not
    // compact; a reason cut to one line with its whole words nowhere; a retry with no words is
    // refused by the service; a taken compaction left drawn.
    withLaidOutViewport();
    onTestFinished(() => {
      vi.restoreAllMocks();
    });
    const fixture = createFixtureBridge({ scenario: EMPTY_SESSION_SCENARIO });
    // Each retry's answer names the item that replaces the failed one, in turn.
    const replacements = [QUEUE_ITEM_B, QUEUE_ITEM_C];
    const answered = withDaemonCall(fixture.bridge, async (call, passThrough) => {
      switch (call.method) {
        case "agent.queueItem.list":
          return { items: [heldCompaction(QUEUE_ITEM_A, AT, "queued")] };
        case "agent.queueItem.create":
          return { state: "queued", queueItemId: replacements.shift(), createdAt: AT };
        default:
          return await passThrough();
      }
    });
    // The open queue tails, each handed the frames a case delivers until it closes.
    const queueTails = new Set<(payload: unknown) => void>();
    const bridge = withDaemonSubscribe(answered.bridge, (passThrough, handler, _, _end, event) => {
      if (event !== RUN_QUEUE_EVENT_STREAM) {
        return passThrough();
      }
      queueTails.add(handler);
      return () => {
        queueTails.delete(handler);
      };
    });
    const deliver = (...items: readonly QueueItemSummary[]): void => {
      act(() => {
        for (const item of items) {
          for (const onFrame of queueTails) {
            onFrame({ changes: [{ cursor: encodeEventCursor(0), item }] });
          }
        }
      });
    };
    // A turn runs, so the compaction the person asked for is held behind it.
    const sessionStore = openSessionStoreWithSystemMessage();
    const mount = async (isServiceUnreachable: boolean): Promise<HTMLElement> => {
      const feed = renderFeed(sessionStore, undefined, TranscriptRow, {
        drawsBody: drawsTranscriptRowBody,
        prepareRow: prepareTranscriptRow,
        isServiceUnreachable,
        fixture: { ...fixture, bridge },
      });
      await settleScheduledRead(fixture.scenarioEngine.clock);
      return feed;
    };
    const waiting = {
      words: "/compact",
      isUndelivered: false,
      lines: [],
      reasonHoverLabel: undefined,
      acts: ["Copy", "Move", "Remove", "Send now"],
    };
    expect(heldRowOf(await mount(true))).toStrictEqual({ ...waiting, lines: ["Queued"] });
    cleanup();
    const feed = await mount(false);
    expect(heldRowOf(feed)).toStrictEqual(waiting);

    deliver(
      heldCompaction(QUEUE_ITEM_A, "2026-09-02T09:00:01.000Z", {
        kind: "failed",
        cause: "compactionCallFailed",
        providerFailureDetail: "stream disconnected before completion",
      }),
    );
    expect(heldRowOf(feed)).toStrictEqual({
      ...waiting,
      isUndelivered: true,
      lines: ["Not delivered · Retry", "stream disconnected before completion"],
      reasonHoverLabel: "stream disconnected before completion",
      acts: ["Retry", "Copy"],
    });
    await settle(() => {
      fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    });
    // The retry's item takes the failed one's row, which waits again as one row.
    deliver(
      heldCompaction(QUEUE_ITEM_A, "2026-09-02T09:00:02.000Z", "superseded"),
      heldCompaction(QUEUE_ITEM_B, "2026-09-02T09:00:02.000Z", "queued"),
    );
    expect(heldRowOf(feed)).toStrictEqual(waiting);

    deliver(
      heldCompaction(QUEUE_ITEM_B, "2026-09-02T09:00:03.000Z", {
        kind: "notCompacted",
        compaction: { status: "failed", reason: "providerError", detail: "Request was aborted." },
      }),
    );
    expect(heldRowOf(feed)).toStrictEqual({
      ...waiting,
      isUndelivered: true,
      lines: ["Not delivered · Retry", "Request was aborted"],
      reasonHoverLabel: "Request was aborted",
      acts: ["Retry", "Copy"],
    });
    await settle(() => {
      fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    });
    expect(
      answered.calls
        .filter((call) => call.method === "agent.queueItem.create")
        .map((call) => call.params),
    ).toStrictEqual(
      [QUEUE_ITEM_A, QUEUE_ITEM_B].map((queueItemId) => ({
        sessionId: sessionStore.sessionId,
        clientIdempotencyKey: queueItemId,
        content: "/compact",
        replacesQueueItemId: queueItemId,
      })),
    );

    // Taken, the log records its admission and no message, so no row of the person's is left.
    deliver(
      heldCompaction(QUEUE_ITEM_B, "2026-09-02T09:00:04.000Z", "superseded"),
      heldCompaction(QUEUE_ITEM_C, "2026-09-02T09:00:04.000Z", "queued"),
    );
    deliver(heldCompaction(QUEUE_ITEM_C, "2026-09-02T09:00:05.000Z", "admitted"));
    expect(screen.queryByText("/compact")).toBeNull();
  });
});

/** When the cases' messages were sent. */
const AT = "2026-09-02T09:00:00.000Z";

/** What the person's prompt hook said when it blocked the message. */
const HOOK_WORDS = "Prompts may not name the release key";

/** No row the feed placed, since the case reads the hook and the note, not the rows. */
const NO_WAITING_ROWS: ReadonlyMap<string, WaitingRow> = new Map();

/** A message row the person's prompt hook blocked, in `HOOK_WORDS`. */
function blockedRow(id: string): QueueItemSummary {
  const row = queueRow(id, "notDelivered", AT);
  if (row.state !== "notDelivered") {
    throw new Error("queueRow drew no not-delivered row");
  }
  return { ...row, notDeliveredReason: { kind: "refusedByHook", words: HOOK_WORDS } };
}

/**
 * The feed's queue reading and waiting rows over one session, and the window's note drawn as the
 * frame draws it.
 */
function BlockedRetryProbe(props: {
  readonly bridge: PlatformBridge;
  readonly clock: Clock;
  readonly queueCalls: QueueCalls;
  readonly sessionStore: SessionStore;
  readonly frameStore: WindowStore;
  readonly onFeed: (feed: QueueFeed) => void;
}): React.JSX.Element | null {
  const { frameStore, onFeed } = props;
  const queue = useQueueFeed(props.bridge, SESSION_ID, props.queueCalls);
  useWaitingRows({
    sessionStore: props.sessionStore,
    frameStore,
    queue,
    waitingRowByKey: NO_WAITING_ROWS,
    hasActiveTurn: false,
    isServiceUnreachable: false,
    clock: props.clock,
  });
  useEffect(() => {
    onFeed(queue);
  }, [queue, onFeed]);
  const note = useWindowStore(frameStore, (state) => state.fadingNote);
  const isWindowFocused = useWindowStore(frameStore, (state) => state.isWindowFocused);
  return note === undefined ? null : (
    <FadingNote
      key={note.id}
      words={note.words}
      durationMs={note.durationMs}
      isWindowFocused={isWindowFocused}
      clock={props.clock}
      onGone={() => {
        frameStore.takeFadingNote(note.id);
      }}
    />
  );
}

/** A third queue item, the second retry's replacement. */
const QUEUE_ITEM_C = "3c4d5e6f-7081-4293-a4b5-b6c7d8e9f0c3";

/**
 * A compaction the person asked for while a turn ran, as the queue reports it at `updatedAt`: in
 * the state named, or not delivered for the reason given in its place.
 */
function heldCompaction(
  id: string,
  updatedAt: string,
  stateOrReason: "queued" | "admitted" | "superseded" | QueueItemNotDeliveredReason,
): QueueItemSummary {
  const compaction = {
    kind: "compaction",
    id: id as QueueItemId,
    position: 0,
    isCompacting: false,
    isSentNow: false,
    createdAt: AT,
    updatedAt,
  } as const;
  return typeof stateOrReason === "string"
    ? { ...compaction, state: stateOrReason }
    : { ...compaction, state: "notDelivered", notDeliveredReason: stateOrReason };
}

interface HeldRowDrawing {
  readonly words: string | undefined;
  readonly isUndelivered: boolean;
  readonly lines: readonly (string | null)[];
  readonly reasonHoverLabel: string | undefined;
  readonly acts: readonly (string | null)[];
}

/**
 * The one waiting row a feed draws, as the person reads it: its words, whether its outline says it
 * was not delivered, the lines under its words, the whole reason its hover label holds, and every
 * act in the row. Throws unless the feed draws exactly one.
 */
function heldRowOf(feed: HTMLElement): HeldRowDrawing {
  const cards = [...feed.querySelectorAll<HTMLElement>(".meridian-message-card--waiting")];
  const [card] = cards;
  if (card === undefined || cards.length > 1) {
    throw new Error(`the feed drew ${String(cards.length)} waiting rows, not one`);
  }
  const row = card.closest(".meridian-transcript-row-layout") ?? card;
  return {
    words: card.querySelector(".meridian-message-card__body")?.textContent ?? undefined,
    isUndelivered: card.classList.contains("meridian-message-card--undelivered"),
    lines: [...card.querySelectorAll(".meridian-waiting-row__notice")].map(
      (line) => line.textContent,
    ),
    reasonHoverLabel:
      card
        .querySelector(".meridian-waiting-row__reason")
        ?.getAttribute(HOVER_LABEL_TEXT_ATTRIBUTE) ?? undefined,
    acts: [...row.querySelectorAll("button")].map(
      (button) => button.getAttribute("aria-label") ?? button.textContent,
    ),
  };
}

/** The queue reading as the placement reads it, with no retry. */
function queueOf(items: readonly QueueItemSummary[]): PlacedQueue {
  return { items, retriedItemFrom: new Map() };
}

/** The ids of the rows a placement draws, in drawn order: the log's, then the waiting rows. */
function drawnIds(placed: PlacedLog): readonly string[] {
  return [...placed.events, ...placed.waitingEvents].map((event) => event.id);
}

/** One event of the session's log, as the store holds it. */
function loggedEvent(
  id: string,
  sequence: number,
  kind: string,
  payload: Readonly<Record<string, unknown>>,
): ProjectedSessionEvent {
  return {
    id,
    sessionId: SESSION_ID,
    sequence,
    cursor: String(sequence),
    kind,
    occurredAt: "2026-09-02T09:00:00.000Z",
    payload,
  };
}
