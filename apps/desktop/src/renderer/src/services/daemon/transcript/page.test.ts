import { expect, it } from "vitest";

import type { EventCursor, SessionId } from "@ai-sidekicks/contracts/session/id";
import type { TranscriptReadResponse } from "@ai-sidekicks/contracts/transcript/operations";

import { PackedText } from "#renderer/lib/text/packed.js";
import { readTranscriptPage } from "./page.js";

it("admits a packed body and stops at a terminal page even when it carries a cursor", () => {
  const nextCursor = "cursor-6" as EventCursor;
  const joinedThrough = "cursor-20" as EventCursor;
  const response: TranscriptReadResponse = {
    entries: [
      {
        kind: "general",
        id: "event-7",
        sessionId: "019b793b-7b60-75e5-8510-ada11a5a44a5" as SessionId,
        sequence: 7,
        cursor: "cursor-at-7" as EventCursor,
        category: "interactiveRequest",
        type: "user.message.sent",
        timestamp: "2026-01-01T11:00:00.000Z",
        actor: "user-a",
        payload: { message: "Done." },
        content: { status: "available", body: "Done.", contentLength: 5 },
      },
    ],
    runs: [],
    hasMore: true,
    nextCursor,
    joinedThrough,
  };

  const page = readTranscriptPage({ status: "served", value: response });
  expect(page.edge).toStrictEqual({ cursor: nextCursor, hasMore: true });
  expect(page.events[0]).toMatchObject({
    id: "event-7",
    cursor: "cursor-at-7",
    kind: "user.message.sent",
    occurredAt: "2026-01-01T11:00:00.000Z",
    actorId: "user-a",
  });
  const content = page.events[0]?.content;
  const body = content?.status === "available" ? content.body : expect.fail("no body");
  expect(body).toBeInstanceOf(PackedText);
  expect(body.slice(0)).toBe("Done.");

  const terminal = readTranscriptPage({ status: "served", value: { ...response, hasMore: false } });
  expect(terminal.edge).toStrictEqual({ cursor: nextCursor, hasMore: false });
});
