import { act, renderHook } from "@testing-library/react";
import { describe, expect, it, onTestFinished, vi } from "vitest";
import type { AgentId } from "@ai-sidekicks/contracts/agent/definition";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type {
  SessionCreateRequest,
  SessionCreateResponse,
  SessionLead,
} from "@ai-sidekicks/contracts/session/directory";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { PROJECT_CLONE_STREAM } from "#shared/daemon/streams.js";
import type { FilePathRef } from "#shared/preload-api.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { DraftStore } from "#renderer/store/drafts.js";
import { SessionStoreRegistry } from "#renderer/store/session/registry.js";
import { WindowStore } from "#renderer/store/window/store.js";
import { bridgeAnswering, withDaemonSubscribe } from "#test/helpers/fixture/bridge.js";
import {
  openingPageLimit,
  offScreenRowLimit,
  readsNothing,
} from "#test/helpers/session/store/fixtures.js";
import { UnsettledClone, type CloneSubmission } from "./clone/submit.js";
import { sessionDestinationActs, sessionDraftAt } from "./destination-acts.js";
import { useSessionStartFlight } from "./hooks/useSessionStartFlight.js";
import type { NewSessionProject } from "./new-session/control-contract.js";
import { pendingCreate } from "./new-session/create.js";
import { cloningSessionFor, startSession } from "./start.js";

const LEAD: SessionLead = {
  providerName: "test-provider" as ProviderId,
  modelId: "test-model",
  effort: "high",
};

const CREATED: SessionCreateResponse = {
  agentId: "019b793b-7b60-75e5-8510-ada11a5ac0df" as AgentId,
  executionMode: "boundRoot",
  isReplay: false,
  leadSequence: 1,
  sessionId: "019b793b-7b60-75e5-8510-ada11a5ac0de" as SessionId,
  shape: "chat",
  state: "active",
  permissionLevel: "readonly",
  sessionMode: "plan",
  lead: { ...LEAD, providerAccountId: null },
};

function openDraft(bridge: PlatformBridge, project?: NewSessionProject) {
  const frameStore = new WindowStore({ initialRoute: { kind: "sessions" } });
  const draftStore = new DraftStore({ maximumDraftCount: 4 });
  const sessionStoreRegistry = new SessionStoreRegistry({
    openingPageLimit,
    offScreenRowLimit,
    read: readsNothing,
  });
  onTestFinished(() => {
    sessionStoreRegistry.disposeAll();
  });
  const context = { frameStore, draftStore, sessionStoreRegistry, bridge };
  const destinations = sessionDestinationActs(context, vi.fn());
  if (project === undefined) {
    destinations.openDraft(undefined);
  } else {
    destinations.openClone(project, true);
  }
  const { route } = frameStore.getState();
  if (route.kind !== "draft") {
    throw new Error("The pick did not open a draft.");
  }
  const draft = sessionDraftAt(context, route.draftId) ?? expect.fail("The draft was lost.");
  const request =
    pendingCreate({
      project,
      lead: LEAD,
      defaultCheckout: "boundRoot",
      permissionLevel: "readonly",
      sessionMode: "plan",
    }) ?? expect.fail("No create for the chosen lead.");
  const recheckDirectory = vi.fn();
  const promote = vi.fn(() => {
    draftStore.discardNewSession(route.draftId);
  });
  const { result } = renderHook(() => useSessionStartFlight(draft.held));
  return { context, draft, request, flight: result.current, recheckDirectory, promote };
}

describe("a draft's first send", () => {
  it("creates only on Send, recovers a lost reply on the same key and promotes once", async () => {
    let answer = false;
    const { bridge, calls } = bridgeAnswering(async (call, passThrough) => {
      if (call.method !== "session.create") {
        return await passThrough();
      }
      if (!answer) {
        throw new Error("The service did not answer.");
      }
      return CREATED;
    });
    const start = openDraft(bridge);
    const { frameStore, sessionStoreRegistry, draftStore } = start.context;
    const { route } = frameStore.getState();
    expect(calls).toHaveLength(0);
    expect(sessionStoreRegistry.openSessionIds).toHaveLength(0);

    await act(async () => {
      expect((await startSession(start)).status).toBe("refused");
    });
    expect(start.recheckDirectory).toHaveBeenCalledTimes(1);
    expect(start.promote).not.toHaveBeenCalled();
    expect(frameStore.getState().route).toStrictEqual(route);

    answer = true;
    await act(async () => {
      const retry = startSession(start);
      expect((await startSession(start)).status).toBe("refused");
      expect((await retry).status).toBe("served");
    });
    const creates = calls.filter((call) => call.method === "session.create");
    expect(creates).toHaveLength(2);
    expect(creates[0]?.params).toMatchObject({
      clientIdempotencyKey: expect.any(String),
      binding: { kind: "chat" },
      lead: LEAD,
      permissionLevel: "readonly",
      sessionMode: "plan",
    });
    expect(creates[1]?.params).toStrictEqual(creates[0]?.params);
    expect(draftStore.peekNewSession(start.draft.draftId)).toBeUndefined();
    expect(sessionStoreRegistry.openSessionIds).toStrictEqual([CREATED.sessionId]);
    expect(start.promote).toHaveBeenCalledTimes(1);
    expect(start.promote).toHaveBeenCalledWith(
      sessionStoreRegistry.peek(CREATED.sessionId),
      CREATED.agentId,
    );
    expect(start.recheckDirectory).toHaveBeenCalledTimes(2);
    expect(frameStore.getState().route).toStrictEqual({
      kind: "session",
      sessionId: CREATED.sessionId,
    });
  });

  it("changes the key with speed and permission, and holds a send if the level differs", async () => {
    let recorded = false;
    const { bridge, calls } = bridgeAnswering(async (call, passThrough) => {
      if (call.method === "session.create.read") {
        return {
          session: recorded ? { ...CREATED, isReplay: true, permissionLevel: "ask" } : null,
        };
      }
      if (call.method === "agent.config.update") {
        return { switch: { status: "pending", switchId: "speed" } };
      }
      if (call.method === "session.permissionLevel.update") {
        return { level: "readonly" };
      }
      if (call.method !== "session.create") {
        return await passThrough();
      }
      if ((call.params as SessionCreateRequest).permissionLevel === "ask") {
        throw new Error("The service did not answer.");
      }
      return {
        ...CREATED,
        lead: { ...CREATED.lead, outputSpeed: "fast" },
        permissionLevel: "yolo",
      };
    });
    const start = openDraft(bridge);
    const ask = { ...start.request, permissionLevel: "ask" as const };
    const fast = { ...ask, lead: { ...LEAD, outputSpeed: "fast" } };
    await act(async () => {
      expect((await startSession({ ...start, request: ask })).status).toBe("refused");
      expect((await startSession({ ...start, request: fast })).status).toBe("refused");
      const outcome = await startSession({
        ...start,
        request: { ...fast, permissionLevel: "readonly" },
      });
      expect(outcome).toMatchObject({ status: "refused", refusal: { code: "permission-changed" } });
    });
    const keys = calls
      .filter((call) => call.method === "session.create")
      .map((call) => (call.params as SessionCreateRequest).clientIdempotencyKey);
    expect(new Set(keys).size).toBe(3);
    expect(calls.filter((call) => call.method === "session.create.read")).toStrictEqual(
      keys.slice(0, 2).map((clientIdempotencyKey) => ({
        method: "session.create.read",
        params: { clientIdempotencyKey },
      })),
    );
    expect(start.promote).toHaveBeenCalledTimes(1);

    // A lost reply after commit leaves one session. Apply the edits to that session.
    const retry = openDraft(bridge);
    await act(async () => {
      expect((await startSession({ ...retry, request: ask })).status).toBe("refused");
      recorded = true;
      const result = await startSession({
        ...retry,
        request: { ...fast, permissionLevel: "readonly" },
      });
      expect(result.status).toBe("served");
    });
    expect(calls.slice(-4)).toMatchObject([
      { method: "session.create" },
      { method: "session.create.read" },
      { method: "agent.config.update", params: { agentId: CREATED.agentId, outputSpeed: "fast" } },
      {
        method: "session.permissionLevel.update",
        params: { sessionId: CREATED.sessionId, level: "readonly" },
      },
    ]);
    expect(retry.promote).toHaveBeenCalledTimes(1);
  });

  it("finishes a canceled clone without waiting for a directory change or taking focus", async () => {
    const projectId = "019b793b-7b60-75e5-8510-ada11a5ac0df" as ProjectId;
    const provisioning = { ...CREATED, shape: "project", state: "provisioning" };
    let attached = false;
    const abandoned = new UnsettledClone();
    let starts = 0;
    const { bridge, calls } = bridgeAnswering(async (call, passThrough) => {
      if (call.method === "project.clone.start") {
        starts += 1;
        if (starts === 1) {
          // Cancel closes the picker before the start reply, which never reaches it.
          abandoned.cancel();
          throw new Error("The clone start reply was lost.");
        }
        if (starts === 2) {
          throw new Error("The next reply was lost after starting.");
        }
        return { projectId };
      }
      if (call.method === "project.clone.cancel") {
        return {};
      }
      if (call.method === "session.create") {
        return provisioning;
      }
      if (call.method === "session.read") {
        return { session: attached ? { ...provisioning, state: "active" } : provisioning };
      }
      return await passThrough();
    });
    const release = vi.fn();
    const canceled = withDaemonSubscribe(bridge, (passThrough, deliver, request, _end, event) => {
      if (event !== PROJECT_CLONE_STREAM) {
        return passThrough();
      }
      expect(request).toStrictEqual({ projectId });
      deliver({ state: "canceled", projectId, step: attached ? "largeFiles" : "clone" });
      return release;
    });
    const onCloned = vi.fn<CloneSubmission["onCloned"]>();
    const parentFolder = "clone-parent" as FilePathRef;
    const url = "https://example.org/team/Source.git";
    const submission: CloneSubmission = {
      bridge: canceled,
      frameStore: new WindowStore({ initialRoute: { kind: "sessions" } }),
      preview: Promise.resolve({
        status: "served",
        value: { folder: "/code", destination: "/code/Source", source: "setting" },
        fileRefs: { "/code": parentFolder },
      }),
      url,
      isCurrent: () => false,
      onCloned,
    };
    await abandoned.submit(submission);
    const { clientIdempotencyKey } = calls[0]?.params as { clientIdempotencyKey: string };
    expect(calls).toStrictEqual([
      { method: "project.clone.start", params: { url, clientIdempotencyKey, parentFolder } },
      { method: "project.clone.cancel", params: { kind: "start", clientIdempotencyKey } },
    ]);
    expect(onCloned).not.toHaveBeenCalled();

    // A deliberate new press gets a fresh key. Recovery still works after navigating away.
    await new UnsettledClone().submit(submission);
    expect(calls).toHaveLength(4);
    expect(calls[2]?.params).not.toEqual(calls[0]?.params);
    expect(calls[3]).toStrictEqual(calls[2]);
    expect(onCloned).toHaveBeenCalledExactlyOnceWith({ projectId, name: "Source" }, false);
    const start = openDraft(canceled, onCloned.mock.calls[0]?.[0]);
    await act(async () => {
      const first = startSession(start);
      sessionDestinationActs(start.context, vi.fn()).openDraft(undefined);
      const { route } = start.context.frameStore.getState();
      expect((await first).status).toBe("served");
      expect(start.context.frameStore.getState().route).toStrictEqual(route);
      const store =
        start.context.sessionStoreRegistry.peek(CREATED.sessionId) ??
        expect.fail("The submitted clone opened no session.");
      const waitForProject =
        cloningSessionFor(start.context, store, undefined)?.waitForProject ??
        expect.fail("A cloning session lost its pending project.");
      const waits = await Promise.all([waitForProject(), waitForProject()]);
      for (const outcome of waits) {
        expect(outcome).toMatchObject({ status: "refused", refusal: { code: "clone-canceled" } });
      }
      expect(release).toHaveBeenCalledTimes(1);

      // A canceled large-file pull leaves the attached session ready to use.
      attached = true;
      expect((await waitForProject()).status).toBe("served");
    });
    expect(calls.find((call) => call.method === "session.create")?.params).toMatchObject({
      binding: { kind: "project", projectId, executionMode: "boundRoot" },
    });
    expect(release).toHaveBeenCalledTimes(2);
  });

  it("leaves the registry alone when the window closed before the reply", async () => {
    const { bridge } = bridgeAnswering(() => Promise.resolve(CREATED));
    const start = openDraft(bridge);
    await act(async () => {
      const first = startSession(start);
      start.context.sessionStoreRegistry.disposeAll();
      expect((await first).status).toBe("refused");
    });
    expect(start.promote).not.toHaveBeenCalled();
    expect(start.context.sessionStoreRegistry.openSessionIds).toHaveLength(0);
  });
});
