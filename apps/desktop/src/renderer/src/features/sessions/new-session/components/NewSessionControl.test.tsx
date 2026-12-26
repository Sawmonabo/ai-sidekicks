import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type { FilePathRef, PickedFolder } from "#shared/preload-api.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { PlatformBridgeProvider } from "#renderer/services/platform/PlatformBridgeProvider.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { WindowStore } from "#renderer/store/window/store.js";
import { bridgeAnswering } from "#test/helpers/fixture/bridge.js";
import { manualGate } from "#test/helpers/held-calls.js";
import { settle } from "#test/helpers/settle.js";
import { NewSessionControl } from "./NewSessionControl.js";

const PROJECT = { projectId: "019b793b-7b60-75e5-8510-ada11a5ac0de" as ProjectId, name: "Web" };
const PICKED = { ref: "file-ref-picked" as FilePathRef, name: "Workspace" };

function mount(
  answer: Parameters<typeof bridgeAnswering>[0],
  choose: () => Promise<PickedFolder | null>,
) {
  const { bridge, calls, engine } = bridgeAnswering(answer);
  const frameStore = new WindowStore({ initialRoute: { kind: "workflows", tab: "runs" } });
  const openDraft = vi.fn();
  const openSession = vi.fn();
  const picking = {
    ...bridge,
    native: {
      ...bridge.native,
      showOpenDialog: choose as PlatformBridge["native"]["showOpenDialog"],
    },
  };
  render(
    <PlatformBridgeProvider bridge={picking} clock={engine.clock}>
      <LiveAnnouncerProvider clock={engine.clock}>
        <NewSessionControl
          bridge={picking}
          frameStore={frameStore}
          recentProjects={{
            entries: [{ ...PROJECT, folderPath: "/dev/Web", vcsType: "git" }],
            isCurrent: () => true,
          }}
          destinations={{ openSession, openDraft, openClone: vi.fn() }}
        />
      </LiveAnnouncerProvider>
    </PlatformBridgeProvider>,
  );
  return { frameStore, calls, openDraft, openSession };
}

async function press(name: string | RegExp): Promise<void> {
  fireEvent.click(screen.getByRole("button", { name }));
  await settle();
}

describe("the New session picker", () => {
  afterEach(cleanup);

  it("restores the prior list on Escape and opens drafts without any daemon call", async () => {
    const { frameStore, openDraft, calls } = mount(
      (_call, passThrough) => passThrough(),
      () => Promise.resolve(null),
    );
    act(() => {
      frameStore.toggleNewSessionPicker();
    });
    const chat = screen.getByRole("button", { name: /^Just chat/u });
    expect(document.activeElement).toBe(chat);
    fireEvent.keyDown(chat, { key: "Escape" });
    expect(frameStore.getState().sessionsTrackList).toBeUndefined();

    act(() => {
      frameStore.toggleSessionsTrackList("notifications");
      frameStore.toggleNewSessionPicker();
    });
    await press("New session");
    expect(frameStore.getState().sessionsTrackList).toBe("notifications");

    await press("New session");
    await press("Open folder…");
    await press(/^Just chat/u);
    await press(PROJECT.name);
    expect(openDraft.mock.calls).toStrictEqual([[undefined], [PROJECT]]);
    expect(calls).toStrictEqual([]);
  });

  it("uses a token only after trust, recovers the project on a feed race and drops late replies", async () => {
    const late = manualGate();
    const { calls, openDraft, openSession } = mount(
      (call) => {
        if (call.method === "repoMount.read") {
          return Promise.resolve({
            origin: { kind: "attached", projectId: PROJECT.projectId },
            displayName: PROJECT.name,
            canonicalRoot: "/dev/notes",
            vcsType: "none",
          });
        }
        if (calls.length === 1) {
          return late.promise.then(() => {
            throw Object.assign(new Error("Already attached"), {
              code: "repoMount.alreadyAttached",
              details: {
                conflictingProjectId: PROJECT.projectId,
                conflictingRepoMountId: "workspace",
              },
            });
          });
        }
        return Promise.resolve({ repoMountId: "workspace" });
      },
      () => Promise.resolve(PICKED),
    );
    await press("New session");
    await press("Open folder…");
    fireEvent.keyDown(screen.getByRole("button", { name: "Attach" }), { key: "Escape" });
    expect(screen.queryByRole("button", { name: "Attach" })).toBeNull();
    await press("Open folder…");
    expect(calls).toHaveLength(0);
    await press("Attach");
    expect(calls).toStrictEqual([
      { method: "repoMount.attach", params: { localPath: PICKED.ref } },
    ]);

    await press("New session");
    await press("New session");
    await settle(late.open);
    expect(openDraft).not.toHaveBeenCalled();
    await press("Open folder…");
    await press("Attach");
    expect(openDraft).toHaveBeenCalledExactlyOnceWith({
      kind: "project",
      projectId: PROJECT.projectId,
      name: "notes",
      executionMode: "boundRoot",
    });
    expect(openSession).not.toHaveBeenCalled();
  });

  it("keeps an attach cause under its row and opens an existing chat without duplicating it", async () => {
    const { calls, openDraft, openSession } = mount(
      (call) => {
        if (call.method === "repoMount.read") {
          return Promise.resolve({ origin: { kind: "managed", sessionId: "existing-chat" } });
        }
        return calls.length === 1
          ? Promise.reject({
              code: -32000,
              message: "Do not display the raw path",
              data: {
                type: "repoMount.rootResolutionFailed",
                fields: { detail: "Permission denied" },
              },
            })
          : Promise.reject({
              code: "repoMount.alreadyAttached",
              details: { conflictingProjectId: null, conflictingRepoMountId: "chat-mount" },
            });
      },
      () => Promise.resolve(PICKED),
    );
    await press("New session");
    await press("Open folder…");
    await press("Attach");
    const picker = screen.getByRole("group", { name: "New session" });
    expect(picker.textContent).toContain("Couldn't attach · Permission denied");
    expect(picker.textContent).not.toContain("raw path");
    await press("Open folder…");
    expect(picker.textContent).not.toContain("Couldn't attach");
    await press("Attach");
    expect(openSession).toHaveBeenCalledExactlyOnceWith("existing-chat");
    expect(openDraft).not.toHaveBeenCalled();
  });
});
