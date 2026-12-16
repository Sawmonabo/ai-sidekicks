// The relay offers open tokens only for designated paths in session events. A request's folder
// member resolves only a token minted for that purpose by the requesting page.

import { REPO_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/repo/methods";
import { SESSION_DIRECTORY_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/session/directory";
import { QUESTION_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/question";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { validateSessionStreamFrame } from "@ai-sidekicks/contracts/session/methods";
import { describe, expect, it } from "vitest";

import {
  eventFileOffers,
  mayOfferPathsToOpen,
  mintTokensForPaths,
  swapTokensForPaths,
} from "./relay.js";
import { FilePathRefs } from "./refs.js";
import { pageOwner } from "./refs.test-support.js";

const SESSION_ID = "00000000-0000-4000-8000-000000000001" as SessionId;

const EVENT_SUBSCRIBE = SESSION_DIRECTORY_METHOD_DESCRIPTORS["session.event.subscribe"].method;

const REPO_MOUNT_ATTACH = REPO_METHOD_DESCRIPTORS["repoMount.attach"].method;

const QUESTION_RESOLVE = QUESTION_METHOD_DESCRIPTORS["question.resolve"].method;

/** One change of a session's event stream carrying an event of `type` with `payload`. */
function streamChange(
  sequence: number,
  category: string,
  type: string,
  payload: Record<string, unknown>,
): { readonly cursor: string; readonly event: unknown } {
  return {
    cursor: String(sequence),
    event: {
      id: `event-${String(sequence)}`,
      sessionId: SESSION_ID,
      sequence,
      occurredAt: "2026-01-01T09:00:00Z",
      category,
      type,
      payload: { sessionId: SESSION_ID, ...payload },
      version: "1.0",
    },
  };
}

/** The notice event a provider's ignored settings file arrives in, and its category. */
const NOTICE = "session.notice.posted";
const NOTICE_CATEGORY = "sessionLifecycle";

describe("a folder attached as a project", () => {
  it("reaches the daemon by the picked folder's path, and never by a path the page wrote", () => {
    const refs = new FilePathRefs();
    const page = pageOwner(1);
    const folder = "/Users/person/work/app";
    const picked = refs.mint(page, "folder", folder);

    expect(swapTokensForPaths(refs, page, REPO_MOUNT_ATTACH, { localPath: picked })).toStrictEqual({
      localPath: folder,
    });
    expect(() =>
      swapTokensForPaths(refs, page, REPO_MOUNT_ATTACH, { localPath: "/Users/person/secrets" }),
    ).toThrow(TypeError);
    // A token minted to open a file is no folder picked to attach.
    const opened = refs.mint(page, "open", folder);
    expect(() => swapTokensForPaths(refs, page, REPO_MOUNT_ATTACH, { localPath: opened })).toThrow(
      TypeError,
    );
  });
});

describe("a session event that offers a path to open", () => {
  it("comes back with a token for the file a provider ignored, and for no other member", () => {
    const refs = new FilePathRefs();
    const page = pageOwner(1);
    const ignoredFile = "/Users/person/project/.claude/settings.json";
    const notice = { kind: "settingsIgnored", provider: "claude", agentId: SESSION_ID };
    const frame = {
      kind: "changes",
      changes: [
        streamChange(1, NOTICE_CATEGORY, NOTICE, { ...notice, file: ignoredFile, line: 3 }),
        streamChange(2, NOTICE_CATEGORY, NOTICE, { ...notice, file: "settings.json", key: "x" }),
        // An event the relay names no path in, carrying a member of the same name.
        streamChange(3, "agentOutput", "agent.message.sent", { file: "/Users/person/notes.md" }),
      ],
    };
    expect(validateSessionStreamFrame(frame)).toBe(true);
    const entries = frame.changes.map((change) => change.event);
    for (const method of [EVENT_SUBSCRIBE, "transcript.read", "transcript.childRun.expand"]) {
      const value = method === EVENT_SUBSCRIBE ? frame : { entries };
      expect(mayOfferPathsToOpen(method, JSON.stringify(value))).toBe(true);
      const minted = mintTokensForPaths(refs, page, method, eventFileOffers(method, value));
      expect(Object.keys(minted)).toStrictEqual([ignoredFile]);
      expect(refs.requirePath(page, minted[ignoredFile], "open")).toBe(ignoredFile);
    }
  });
});

describe("a question card's answers", () => {
  it("cross with a path page's folder token swapped for its path, the rest as sent", () => {
    const refs = new FilePathRefs();
    const page = pageOwner(1);
    const folder = "/Users/person/projects/app";
    const folderRef = refs.mint(page, "folder", folder);
    const answersWith = (path: string): unknown => ({
      questionId: SESSION_ID,
      answers: [
        // A token typed as text is an answer's words, not a path, and crosses as sent.
        { kind: "typed", text: folderRef },
        { kind: "path", path },
        { kind: "skipped" },
      ],
    });

    expect(swapTokensForPaths(refs, page, QUESTION_RESOLVE, answersWith(folderRef))).toEqual({
      questionId: SESSION_ID,
      answers: [
        { kind: "typed", text: folderRef },
        { kind: "path", path: folder },
        { kind: "skipped" },
      ],
    });
    // A raw path, and a token minted for another purpose, never reach the daemon.
    for (const unminted of [folder, refs.mint(page, "attach", folder)]) {
      expect(() => swapTokensForPaths(refs, page, QUESTION_RESOLVE, answersWith(unminted))).toThrow(
        TypeError,
      );
    }
    // A tool server's form closed unanswered carries no answers and crosses as sent.
    const closed = { questionId: SESSION_ID, close: "declined" };
    expect(swapTokensForPaths(refs, page, QUESTION_RESOLVE, closed)).toBe(closed);
  });
});
