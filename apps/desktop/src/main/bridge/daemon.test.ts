// Main's part in the page's daemon wire. A window's file tokens are put back as their paths for the
// helper, and a raw path or a token minted for another purpose is refused; a served reply's paths
// get tokens the window opens by, and a pasted picture the service copied is removed. The status
// topic speaks with no service linked, the current state first, and ends with the page.

import { randomUUID } from "node:crypto";

import { REPO_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/repo/methods";
import { SESSION_DRAFT_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/session/draft";
import { SESSION_INSPECTOR_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/session/inspector";
import { WORKFLOW_STEP_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/workflow/run/step/methods";
import { describe, expect, it, vi } from "vitest";

import type { MainProcessState } from "#shared/daemon/status-topic.js";
import { DaemonLink, unlinkedState } from "../services/daemon/link/status.js";
import { answerFilePathAsk, MainTopics, type DaemonSubscriber } from "./daemon.js";
import { FilePathRefs } from "./file-path/refs.js";
import { pageOwner } from "./file-path/refs.test-support.js";

const SUBMIT = WORKFLOW_STEP_METHOD_DESCRIPTORS["workflow.humanForm.submit"].method;
const ATTACH = SESSION_DRAFT_METHOD_DESCRIPTORS["session.attachment.add"].method;
const MEMORY_READ = SESSION_INSPECTOR_METHOD_DESCRIPTORS["session.memory.read"].method;

/** The window a call comes from. */
const WINDOW = pageOwner(1);

/** A human form's submit carrying `path` as its picked folder, and a token in a text answer. */
function submitWith(path: string, note: string): unknown {
  return {
    workflowRunId: "00000000-0000-4000-8000-000000000002",
    nodeId: "review",
    attempt: 1,
    executionIndex: 1,
    // A token in `fields` is an answer's text, not a path, and crosses as sent.
    fields: { note },
    paths: [{ field: "where", path }],
    expectedRevision: 1,
  };
}

/** A page main can be told has navigated to a new document, or gone, with what it was sent. */
function pageThatCanGo(): DaemonSubscriber & {
  readonly navigate: () => void;
  readonly destroy: () => void;
} {
  const owner = pageOwner(2);
  return { ...owner, send: vi.fn() };
}

describe("a window's file tokens", () => {
  it("puts a picked folder's token back as its path, and refuses a raw path or another purpose's token", () => {
    const filePathRefs = new FilePathRefs();
    const services = { filePathRefs, pastedImages: { removeCopied: vi.fn() } };
    const folder = "/Users/person/projects/app";
    const folderRef = filePathRefs.mint(WINDOW, "folder", folder);
    const attachRef = filePathRefs.mint(WINDOW, "attach", folder);
    const repoMountId = randomUUID();
    const clone = { url: "https://example.org/app.git", clientIdempotencyKey: randomUUID() };
    const preview = REPO_METHOD_DESCRIPTORS["project.clone.folder.read"].method;
    const start = REPO_METHOD_DESCRIPTORS["project.clone.start"].method;
    const minted = answerFilePathAsk(services, WINDOW, {
      kind: "filePaths.mint",
      askId: 3,
      windowId: WINDOW.id,
      method: preview,
      params: {},
      value: { folder, source: "setting" },
    });
    if (minted.kind !== "filePaths.minted") {
      throw new Error("Expected a clone parent");
    }
    const parent = minted.fileRefs[folder] ?? expect.fail("Missing clone parent");

    for (const [method, paramsWith] of [
      [SUBMIT, (path: string) => submitWith(path, folderRef)],
      [
        REPO_METHOD_DESCRIPTORS["repoMount.move"].method,
        (localPath: string) => ({ repoMountId, localPath }),
      ],
      [REPO_METHOD_DESCRIPTORS["repoMount.attach"].method, (localPath: string) => ({ localPath })],
      [preview, (parentFolder: string) => ({ parentFolder })],
      [start, (parentFolder: string) => ({ ...clone, parentFolder })],
    ] as const) {
      const swap = (path: string) =>
        answerFilePathAsk(services, WINDOW, {
          kind: "filePaths.swap",
          askId: 4,
          windowId: WINDOW.id,
          method,
          params: paramsWith(path),
        });
      expect(swap(method === start ? parent : folderRef)).toStrictEqual({
        kind: "filePaths.swapped",
        askId: 4,
        params: paramsWith(folder),
        readsReply: method === preview,
      });
      expect(() => swap(method === start ? folderRef : parent)).toThrow(TypeError);
      expect(() => swap(folder)).toThrow(TypeError);
      expect(() => swap(attachRef)).toThrow(TypeError);
    }
  });

  it("mints a token for each path a reply offers, and removes the pasted pictures the service copied", () => {
    const filePathRefs = new FilePathRefs();
    const removeCopied = vi.fn();
    const services = { filePathRefs, pastedImages: { removeCopied } };
    const memoryFile = "/Users/person/.claude/projects/app/CLAUDE.md";
    const memoryFolder = "/Users/person/.claude/projects/app/memory";
    const readReply = {
      kind: "filePaths.mint",
      askId: 6,
      windowId: WINDOW.id,
      method: MEMORY_READ,
      params: { sessionId: "00000000-0000-4000-8000-000000000001" },
      value: {
        entries: [
          { path: memoryFile, kind: "file" },
          { path: memoryFolder, kind: "folder" },
          { path: "-a Terminal", kind: "file" },
        ],
      },
    } as const;
    const minted = answerFilePathAsk(services, WINDOW, readReply);
    if (minted.kind !== "filePaths.minted") {
      throw new Error("expected tokens");
    }

    expect(Object.keys(minted.fileRefs)).toHaveLength(2);
    for (const path of [memoryFile, memoryFolder]) {
      expect(filePathRefs.requirePath(WINDOW, minted.fileRefs[path], "open")).toBe(path);
    }
    expect(answerFilePathAsk(services, WINDOW, readReply)).toStrictEqual(minted);

    removeCopied.mockClear();
    const stagedId = randomUUID();
    const refusedStagingId = randomUUID();
    const resourceId = randomUUID();
    answerFilePathAsk(services, WINDOW, {
      kind: "filePaths.mint",
      askId: 7,
      windowId: WINDOW.id,
      method: ATTACH,
      params: {
        items: [
          { kind: "file", clientStagingId: stagedId, path: "/pasted/one.png" },
          { kind: "file", clientStagingId: refusedStagingId, path: "/pasted/two.png" },
          { kind: "file", clientStagingId: stagedId, path: "/pasted/duplicate.png" },
          { kind: "mcpResource", clientStagingId: resourceId, serverName: "docs", uri: "docs:a" },
          { kind: "file", clientStagingId: resourceId, path: "/pasted/uncopied.png" },
        ],
      },
      value: {
        staged: [
          { clientStagingId: stagedId, artifactId: randomUUID() },
          { clientStagingId: resourceId, artifactId: randomUUID() },
        ],
        refused: [{ clientStagingId: refusedStagingId }],
      },
    });
    expect(removeCopied).toHaveBeenCalledExactlyOnceWith(WINDOW, ["/pasted/one.png"]);
  });
});

describe("main's topics", () => {
  it("delivers the link's state from before any service answers, the current one first, until the page goes", () => {
    const link = new DaemonLink();
    const log = { write: vi.fn() };
    const topics = new MainTopics({ link, topics: {}, log });
    const page = pageThatCanGo();
    const subscriptionId = randomUUID();

    expect(topics.open(page, { subscriptionId, event: "daemon.status", params: {} })).toStrictEqual(
      { outcome: "opened" },
    );
    link.report(unlinkedState({ kind: "starting" }));
    page.destroy();
    link.report(unlinkedState({ kind: "stopped" }));

    const delivered = vi
      .mocked(page.send)
      .mock.calls.map(([, , state]) => (state as MainProcessState).connection.kind);
    expect(delivered).toStrictEqual(["connecting", "starting"]);
  });

  it("refuses a topic it does not serve and a status topic opened with a request, opening nothing", () => {
    const link = new DaemonLink();
    const opener = vi.fn();
    const topics = new MainTopics({
      link,
      topics: { "machine.feed": opener },
      log: { write: vi.fn() },
    });
    const page = pageThatCanGo();

    for (const request of [
      { subscriptionId: randomUUID(), event: "daemon.stop", params: {} },
      { subscriptionId: randomUUID(), event: "daemon.status", params: { sessionId: "s" } },
      { subscriptionId: 7, event: "daemon.status", params: {} },
    ]) {
      expect(topics.open(page, request), JSON.stringify(request)).toStrictEqual({
        outcome: "unsendable",
      });
    }
    expect(page.send).not.toHaveBeenCalled();
    expect(opener).not.toHaveBeenCalled();
  });

  it("tells the page how a held topic ended, closes the rest when it navigates, and says nothing after", () => {
    const ends: ((end: { readonly reason: "completed" }) => void)[] = [];
    const close = vi.fn();
    const topics = new MainTopics({
      link: new DaemonLink(),
      topics: {
        feed: (_params, _deliver, onEnded) => {
          ends.push(onEnded);
          return { outcome: "opened", close };
        },
      },
      log: { write: vi.fn() },
    });
    const page = pageThatCanGo();
    const [ended, held] = [randomUUID(), randomUUID()];
    topics.open(page, { subscriptionId: ended, event: "feed", params: {} });
    topics.open(page, { subscriptionId: held, event: "feed", params: {} });

    ends[0]?.({ reason: "completed" });
    page.navigate();
    ends[1]?.({ reason: "completed" });

    expect(vi.mocked(page.send).mock.calls).toStrictEqual([
      ["daemon.subscriptionEnd", ended, { reason: "completed" }],
    ]);
    expect(close).toHaveBeenCalledTimes(1);
  });
});
