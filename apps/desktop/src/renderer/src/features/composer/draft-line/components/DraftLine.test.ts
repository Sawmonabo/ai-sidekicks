// The message line, Send, and the draft beneath them: an unsent body lives in the supplied
// draft store, and a send that fails puts what the person wrote back into it (a line with its own
// copy would lose it). Two presses inside one frame send once, since the first takes the draft,
// and a line-reading command sent with Send runs instead of going out as a message. `/compact`
// clears the line once compaction starts, is held or succeeds. A refusal keeps the draft and
// shows the reason beside the message box until the next keystroke.

import { act, fireEvent } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { SessionContextCompactResponse } from "@ai-sidekicks/contracts/provider/driver/compaction";
import type { QueueItemId } from "@ai-sidekicks/contracts/run/queue";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionContextReading } from "@ai-sidekicks/contracts/session/inspector";
import { AGENT_LIST_STREAM, SESSION_CONTEXT_STREAM } from "#shared/daemon/streams.js";
import { agentEntry, agentListAcknowledgment } from "#renderer/store/agents/list.test-support.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { commandRegistry } from "#renderer/registries/commands/registry.js";
import { MAXIMUM_LIVE_DRAFT_COUNT } from "#renderer/store/persistence/caps.js";
import { DraftStore } from "#renderer/store/drafts.js";
import { QUEUE_CREATED, SESSION_ID, sendCallsAnswering } from "../send/router.test-support.js";
import {
  WORKFLOW_COMMAND_ROOT,
  WORKFLOW_RUN_COMMAND_PREFILL,
} from "../../command-list/workflow/grammar.js";
import {
  fixtureWorkflowStartOperations,
  recordedWorkflowCalls,
} from "../../command-list/workflow/start-from-line.test-support.js";
import { WORKFLOW_START_COMMAND_GROUP } from "../../command-list/workflow/hooks/useWorkflowStartPrefill.js";
import {
  mountDraftLine,
  mountOverLead,
  openSessionStore,
  pressSend,
} from "./DraftLine.test-support.js";
import {
  bridgeAnswering,
  withDaemonSubscribe,
  type RecordedDaemonCall,
} from "#test/helpers/fixture/bridge.js";
import { crossMacrotaskBoundary } from "#test/helpers/macrotask-boundary.js";

describe("DraftLine — the unsent body lives in the supplied draft store", () => {
  it("restores each session's draft after visiting the other", () => {
    const draftStore = new DraftStore({
      maximumDraftCount: MAXIMUM_LIVE_DRAFT_COUNT,
    });
    const sessionStore = openSessionStore();
    const calls = sendCallsAnswering(async () => undefined);

    const first = mountDraftLine({ calls, draftStore, sessionStore });
    fireEvent.change(first.line, { target: { value: "half a thought" } });
    first.result.unmount();

    const otherSession = openSessionStore("5e6f7a8b-9c0d-4e1f-8a2b-3c4d5e6f7a8b");
    const other = mountDraftLine({ calls, draftStore, sessionStore: otherSession });
    expect(other.line.value).toBe("");
    fireEvent.change(other.line, { target: { value: "a separate draft" } });
    other.result.unmount();

    const returned = mountDraftLine({ calls, draftStore, sessionStore });
    expect(returned.line.value).toBe("half a thought");
    returned.result.unmount();
    expect(mountDraftLine({ calls, draftStore, sessionStore: otherSession }).line.value).toBe(
      "a separate draft",
    );
  });

  it("keeps the text while the lead's run starts and settles, and Send sends that text", async () => {
    // The composer is re-addressed at the lead's run when it starts and at the session when it
    // settles; the draft is the session's, so neither moment may empty the line or leave Send
    // reading a different draft than the one on screen.
    const sentBodies: string[] = [];
    const bar = mountOverLead(
      sendCallsAnswering(async (call) => {
        sentBodies.push((call.params as { readonly content: string }).content);
        return QUEUE_CREATED;
      }),
    );
    fireEvent.change(bar.line(), { target: { value: "half a thought" } });

    bar.startLeadRun();
    expect(bar.line().value).toBe("half a thought");

    bar.settleLeadRun();
    expect(bar.line().value).toBe("half a thought");

    await act(async () => {
      pressSend(bar.result.container);
    });
    expect(sentBodies).toStrictEqual(["half a thought"]);
    expect(bar.line().value).toBe("");
  });

  it("clears the draft at the press, leaving nothing for the next mount to restore", async () => {
    const draftStore = new DraftStore({
      maximumDraftCount: MAXIMUM_LIVE_DRAFT_COUNT,
    });
    const sessionStore = openSessionStore();
    const settle = vi.fn(async () => QUEUE_CREATED);

    const { line, result } = mountDraftLine({
      calls: sendCallsAnswering(settle),
      draftStore,
      sessionStore,
    });
    fireEvent.change(line, { target: { value: "ship it" } });
    await act(async () => {
      pressSend(result.container);
    });

    expect(settle).toHaveBeenCalledTimes(1);
    expect(line.value).toBe("");
    result.unmount();
    // A settled send leaves nothing for the next mount to restore.
    expect(
      mountDraftLine({ calls: sendCallsAnswering(settle), draftStore, sessionStore }).line.value,
    ).toBe("");
  });
});

describe("DraftLine — a failed message comes back", () => {
  it.each(["without", "with"])(
    "restores a failed message %s newer typing and leaves only `Send failed`",
    async (typing) => {
      let rejectSend: (rejection: unknown) => void = () => undefined;
      const sessionStore = openSessionStore();
      const { line, result } = mountDraftLine({
        calls: sendCallsAnswering(
          async () =>
            await new Promise((_resolve, reject) => {
              rejectSend = reject;
            }),
        ),
        draftStore: new DraftStore({ maximumDraftCount: MAXIMUM_LIVE_DRAFT_COUNT }),
        sessionStore,
      });

      fireEvent.change(line, { target: { value: "keep going on the parser" } });
      // A native pointer press moves focus before click.
      result.getByRole("button", { name: "Send" }).focus();
      await act(async () => {
        pressSend(result.container);
      });
      expect(line.ownerDocument.activeElement).toBe(line);
      // In the flow from the press, before the service answers, and out of the line.
      const [pressed] = sessionStore.sentMessages.snapshot();
      expect(pressed).toStrictEqual({
        kind: "sent",
        key: expect.any(String),
        content: "keep going on the parser",
        sentAt: expect.any(String),
      });
      expect(line.value).toBe("");

      if (typing === "with") {
        fireEvent.change(line, {
          target: { value: "one three", selectionStart: 3, selectionEnd: 3 },
        });
      }
      await act(async () => {
        rejectSend({
          code: "agent.queueItem.persistenceUnavailable",
          message: "The queue cannot be stored right now.",
        });
      });

      if (typing === "with") {
        expect(line.value).toBe("keep going on the parser\none three");
        expect(line.value.slice(0, line.selectionStart)).toBe("keep going on the parser\none");
        expect(line.value.slice(line.selectionEnd)).toBe(" three");
      } else {
        expect(line.value).toBe("keep going on the parser");
      }
      expect(sessionStore.sentMessages.snapshot()).toStrictEqual([
        {
          kind: "failed",
          key: pressed?.key,
          label: "Send failed",
          failedAt: expect.any(String),
          afterEventId: undefined,
        },
      ]);
      expect(result.container.querySelector(".meridian-refusal--inline")).toBeNull();
    },
  );
});

describe("DraftLine — one send in flight", () => {
  it("dispatches once for two Send presses in one frame and accepts the next draft", async () => {
    // Both presses run before React re-renders; the first takes the draft at the press, so the
    // second finds nothing to send. A press that left the draft until the reply sends it twice.
    const settleCalls: string[] = [];
    let releaseFirstCall: () => void = () => undefined;
    const pending = new Promise<void>((resolve) => {
      releaseFirstCall = resolve;
    });
    const draftStore = new DraftStore({
      maximumDraftCount: MAXIMUM_LIVE_DRAFT_COUNT,
    });
    const { line, result } = mountDraftLine({
      calls: sendCallsAnswering(async ({ method }) => {
        settleCalls.push(method);
        await pending;
        return QUEUE_CREATED;
      }),
      draftStore,
      sessionStore: openSessionStore(),
    });

    fireEvent.change(line, { target: { value: "once, please" } });
    await act(async () => {
      pressSend(result.container);
      pressSend(result.container);
    });
    expect(settleCalls).toStrictEqual(["agent.queueItem.create"]);
    expect(line.value).toBe("");

    await act(async () => {
      releaseFirstCall();
      await pending;
    });
    expect(settleCalls).toStrictEqual(["agent.queueItem.create"]);

    fireEvent.change(line, { target: { value: "a second draft" } });
    await act(async () => {
      pressSend(result.container);
    });
    expect(settleCalls).toStrictEqual(["agent.queueItem.create", "agent.queueItem.create"]);
    expect(line.value).toBe("");
  });
});

describe("DraftLine — Send runs a line-reading command", () => {
  afterEach(() => {
    commandRegistry.unregister(WORKFLOW_COMMAND_ROOT);
  });

  it("starts only the exact workflow name and sends other lines as typed", async () => {
    // Registered here as the palette entry would register it: the executor sends an unlisted
    // name as typed before any handler runs.
    commandRegistry.register({
      id: WORKFLOW_COMMAND_ROOT,
      title: "Run a workflow",
      group: WORKFLOW_START_COMMAND_GROUP,
      run: () => undefined,
    });
    const sentBodies: string[] = [];
    const workflowCalls = recordedWorkflowCalls();
    const { line, result } = mountDraftLine({
      calls: sendCallsAnswering(async ({ method, params }) => {
        expect(method).toBe("agent.queueItem.create");
        sentBodies.push((params as { readonly content: string }).content);
        return QUEUE_CREATED;
      }),
      draftStore: new DraftStore({ maximumDraftCount: MAXIMUM_LIVE_DRAFT_COUNT }),
      sessionStore: openSessionStore(),
      workflowStartOperations: fixtureWorkflowStartOperations({
        definitions: [{ name: "nightly-review" }],
        calls: workflowCalls,
      }),
    });

    const ordinaryLines = [
      `${WORKFLOW_RUN_COMMAND_PREFILL}nightly`,
      "/workflow stop nightly-review",
    ];
    for (const value of ordinaryLines) {
      fireEvent.change(line, { target: { value } });
      await act(async () => {
        pressSend(result.container);
      });
      expect(workflowCalls.started).toStrictEqual([]);
    }

    fireEvent.change(line, {
      target: { value: `${WORKFLOW_RUN_COMMAND_PREFILL}nightly-review` },
    });
    await act(async () => {
      pressSend(result.container);
    });

    expect(workflowCalls.started).toStrictEqual([
      {
        clientIdempotencyKey: expect.any(String),
        workflowVersionId: "version-nightly-review",
        sessionId: SESSION_ID,
        mode: "chat",
      },
    ]);
    expect(sentBodies).toStrictEqual(ordinaryLines);
  });
});

describe("DraftLine — `/compact` compacts the session", () => {
  it("keeps the draft when compaction never starts and shows why until the next keystroke", async () => {
    const answers: readonly (readonly [SessionContextCompactResponse, string])[] = [
      [
        { status: "refused", reason: "noConversation" },
        "Couldn't compact · Conversation too short",
      ],
      [
        { status: "failed", reason: "nothingToCompact", detail: "No messages to compact" },
        "Couldn't compact · Conversation too short",
      ],
      [{ status: "failed", reason: "notCompacted" }, "Couldn't compact"],
    ];
    for (const [answer, drawnLine] of answers) {
      const compaction = compactionBridge(async () => answer);
      const queue = vi.fn(async () => QUEUE_CREATED);
      const { line, result } = mountDraftLine({
        calls: sendCallsAnswering(queue),
        draftStore: new DraftStore({ maximumDraftCount: MAXIMUM_LIVE_DRAFT_COUNT }),
        sessionStore: openSessionStore(),
        bridge: compaction.bridge,
      });

      await sendLine(line, result.container, "/compact");

      expect(compaction.compactions()).toHaveLength(1);
      expect(queue).not.toHaveBeenCalled();
      expect(line.value).toBe("/compact");
      expect(answerLine(result.container)).toBe(drawnLine);
      fireEvent.keyDown(line, { key: "a" });
      expect(answerLine(result.container)).toBeUndefined();
      result.unmount();
    }
  });

  it("clears the line once the compaction is held or starts, and draws a later failure", async () => {
    let answerStarted: (answer: SessionContextCompactResponse) => void = () => undefined;
    const compaction = compactionBridge(async (nth) =>
      nth === 0
        ? { status: "held", queueItemId: "6f7a8b9c-0d1e-4f2a-8b3c-4d5e6f7a8b9c" as QueueItemId }
        : await new Promise<SessionContextCompactResponse>((resolve) => {
            answerStarted = resolve;
          }),
    );
    const queue = vi.fn(async () => QUEUE_CREATED);
    const { line, result } = mountDraftLine({
      calls: sendCallsAnswering(queue),
      draftStore: new DraftStore({ maximumDraftCount: MAXIMUM_LIVE_DRAFT_COUNT }),
      sessionStore: openSessionStore(),
      bridge: compaction.bridge,
    });
    await compaction.deliverReading(IDLE_READING);

    // Held behind the running turn: the line clears and draws nothing.
    await sendLine(line, result.container, "/compact");
    expect(line.value).toBe("");
    expect(answerLine(result.container)).toBeUndefined();

    // Asked and not yet started: the line holds its word until the reading says it started.
    await sendLine(line, result.container, "/compact");
    expect(line.value).toBe("/compact");
    await compaction.deliverReading({ ...IDLE_READING, isCompacting: true });
    expect(line.value).toBe("");
    expect(answerLine(result.container)).toBeUndefined();

    await act(async () => {
      answerStarted({
        status: "failed",
        reason: "notCompacted",
        detail: "Request was aborted.",
      });
      await crossMacrotaskBoundary();
    });
    expect(compaction.compactions()).toHaveLength(2);
    expect(queue).not.toHaveBeenCalled();
    expect(line.value).toBe("");
    expect(answerLine(result.container)).toBe("Couldn't compact · Request was aborted");
  });

  it("compacts for `/compact` alone and keeps unsupported arguments in the draft", async () => {
    const queue = vi.fn(async () => QUEUE_CREATED);
    const compaction = compactionBridge(async () => ({ status: "applied" }));
    const { line, result } = mountDraftLine({
      calls: sendCallsAnswering(queue),
      draftStore: new DraftStore({ maximumDraftCount: MAXIMUM_LIVE_DRAFT_COUNT }),
      sessionStore: openSessionStore(),
      bridge: compaction.bridge,
    });

    await sendLine(line, result.container, "/compact");
    expect(compaction.compactions()).toHaveLength(1);
    expect(line.value).toBe("");
    expect(answerLine(result.container)).toBeUndefined();

    const draft = "/compact keep the parser decisions";
    await sendLine(line, result.container, draft);
    expect(line.value).toBe(draft);
    expect(answerLine(result.container)).toBe(
      "Couldn't run /compact · Use /compact without arguments",
    );
    expect(queue).not.toHaveBeenCalled();
    expect(compaction.compactions()).toHaveLength(1);
  });
});

const LEAD = agentEntry("019b7b30-0280-7c3d-8110-cca0117a0151", "Lead");

/** The session's reading at rest, before any compaction. */
const IDLE_READING: SessionContextReading = {
  sessionId: SESSION_ID as SessionId,
  provider: LEAD.binding.providerName,
  windowTokens: 200_000,
  compaction: {
    modelWindowTokens: 200_000,
    boundPercent: 80,
    topStopPercent: 95,
    bottomStopPercent: null,
    sessionOverride: false,
  },
  usage: null,
  isCompacting: false,
};

/** A session bridge that answers the compaction call as the case says. */
interface CompactionBridge {
  readonly bridge: PlatformBridge;
  /** Every `session.context.compact` the composer asked. */
  compactions(): readonly RecordedDaemonCall[];
  /** Hand the composer's context follow one reading, as the service sends it. */
  deliverReading(reading: SessionContextReading): Promise<void>;
}

/** `answer` is handed how many compactions were asked before this one. */
function compactionBridge(
  answer: (nth: number) => Promise<SessionContextCompactResponse>,
): CompactionBridge {
  let askedCount = 0;
  const answering = bridgeAnswering(async (call, passThrough) => {
    if (call.method !== "session.context.compact") {
      return await passThrough();
    }
    askedCount += 1;
    return await answer(askedCount - 1);
  });
  let deliver: (payload: unknown) => void = () => undefined;
  const bridge = withDaemonSubscribe(
    answering.bridge,
    (passThrough, handler, _request, _onEnded, event) => {
      if (event === AGENT_LIST_STREAM) {
        handler(agentListAcknowledgment([LEAD]));
        return () => undefined;
      }
      if (event !== SESSION_CONTEXT_STREAM) {
        return passThrough();
      }
      deliver = handler;
      return () => undefined;
    },
  );
  return {
    bridge,
    compactions: () => answering.calls.filter((call) => call.method === "session.context.compact"),
    deliverReading: async (reading) => {
      await act(async () => {
        deliver({ reading });
        deliver({ addresses: [] });
        await crossMacrotaskBoundary();
      });
    },
  };
}

/** Type `text` into the line and press Send, letting the act settle. */
async function sendLine(
  line: HTMLTextAreaElement,
  container: HTMLElement,
  text: string,
): Promise<void> {
  fireEvent.change(line, { target: { value: text } });
  await act(async () => {
    pressSend(container);
    await crossMacrotaskBoundary();
  });
}

/** The words of the one line beside the message box, or `undefined` while none is drawn. */
function answerLine(container: HTMLElement): string | undefined {
  return container.querySelector(".meridian-composer__send-refusal")?.textContent ?? undefined;
}
