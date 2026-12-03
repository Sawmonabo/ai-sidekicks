// The message line, Send, and the draft beneath them: an unsent body lives in the supplied
// draft store, and a send that fails puts what the person wrote back into it (a line with its own
// copy would lose it). Two presses inside one frame send once, since the first takes the draft,
// and a line-reading command sent with Send runs instead of going out as a message.

import { act, fireEvent } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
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
  it("takes its row out, puts the words back and leaves `Send failed` with the code's words", async () => {
    // Nothing reached the queue, so the words go back to the line and one line in the flow says
    // why, in the code's words and never the service's sentence.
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
    await act(async () => {
      pressSend(result.container);
    });
    // In the flow from the press, before the service answers, and out of the line.
    const [pressed] = sessionStore.sentMessages.snapshot();
    expect(pressed).toStrictEqual({
      kind: "sent",
      key: expect.any(String),
      content: "keep going on the parser",
      sentAt: expect.any(String),
    });
    expect(line.value).toBe("");

    await act(async () => {
      rejectSend({
        code: "agent.queueItem.persistenceUnavailable",
        message: "The queue cannot be stored right now.",
      });
    });

    expect(line.value).toBe("keep going on the parser");
    expect(sessionStore.sentMessages.snapshot()).toStrictEqual([
      {
        kind: "failed",
        key: pressed?.key,
        label: "Send failed · Sidekick queue item persistence unavailable",
        failedAt: expect.any(String),
        afterEventId: undefined,
      },
    ]);
    expect(result.container.querySelector(".meridian-refusal--inline")).toBeNull();
  });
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
