// How a change settles in place: one line per grade saying when it takes effect, and one line per
// running session it failed on, named as the session list names it, and drawn only once the list
// names it. No grade, outcome value, error code, session id or loading word reaches the line.

import { cleanup, render } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import type {
  McpApplicationGrade,
  McpLiveApplicationResult,
} from "@ai-sidekicks/contracts/mcp/server";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { RuntimeBindingId } from "@ai-sidekicks/contracts/provider/driver/runtime-binding";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { ManualClock } from "#renderer/lib/clock.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import { sessionListEntry } from "#renderer/store/session/directory/state.test-support.js";
import type { McpMutationOutcome } from "../mutation.js";
import { MutationOutcomeLine } from "./MutationOutcomeLine.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { ServedProviderSections } from "#renderer/store/providers/ServedProviderSections.test-support.js";
import { withAnnouncer } from "#test/helpers/app/frame-fixtures.js";
import { spiedAnnouncer } from "#test/helpers/spied-announcer.js";

afterEach(() => {
  cleanup();
});

const TITLED_SESSION = "019b7892-1a00-7c31-8110-cca0117a0601" as SessionId;
const UNTITLED_CHAT = "019b7892-1a00-7c31-8110-cca0117a0602" as SessionId;
const UNTITLED_PROJECT = "019b7892-1a00-7c31-8110-cca0117a0603" as SessionId;
const UNLISTED_SESSION = "019b7892-1a00-7c31-8110-cca0117a0604" as SessionId;
const APPLIED_SESSION = "019b7892-1a00-7c31-8110-cca0117a0605" as SessionId;

const DIRECTORY: SessionDirectoryState = {
  status: "served",
  chatCount: 1,
  sessions: [
    sessionListEntry({ sessionId: TITLED_SESSION, name: "Refresh-token expiry" }),
    sessionListEntry({ sessionId: UNTITLED_CHAT, shape: "chat" }),
    sessionListEntry({ sessionId: UNTITLED_PROJECT }),
    sessionListEntry({ sessionId: APPLIED_SESSION, name: "Tidy the docs" }),
  ],
};

function settledOn(
  grades: readonly McpApplicationGrade[],
  liveResults?: readonly McpLiveApplicationResult[],
): McpMutationOutcome {
  return {
    kind: "settled",
    binding: { provider: "codex" as ProviderId, scope: "user", serverName: "issue-tracker" },
    settlement: { grades, liveResults },
  };
}

function linesOf(container: HTMLElement): readonly (string | null)[] {
  return [...container.querySelectorAll(".meridian-mcp__outcome p")].map(
    (line) => line.textContent,
  );
}

describe("MutationOutcomeLine", () => {
  it("says when each grade takes effect, naming the provider whose settings it reached", () => {
    const drawn: readonly [McpApplicationGrade, string][] = [
      ["liveReconcile", "Applied to running sessions."],
      ["userConfigWrite", "Saved to Codex's settings. New sessions use it."],
      ["nextRun", "Saved. The next session uses it."],
      ["daemonEnforced", "In force now."],
    ];
    for (const [grade, line] of drawn) {
      const { container, unmount } = render(
        <MutationOutcomeLine
          outcome={settledOn([grade])}
          sessionDirectory={DIRECTORY}
          clock={new ManualClock(0)}
        />,
        { wrapper: withAnnouncer(ServedProviderSections) },
      );
      expect(linesOf(container)).toStrictEqual([line]);
      expect(container.textContent).not.toContain(grade);
      unmount();
    }
  });

  it("names each running session the change failed on as the session list names it", () => {
    const failedOn = (sessionId: SessionId): McpLiveApplicationResult => ({
      sessionId,
      bindingId: `leg-${sessionId}` as RuntimeBindingId,
      outcome: "failed",
      errorCode: "mcp.server.configWriteConflict",
    });
    const { announcer, spoken } = spiedAnnouncer();
    const { container } = render(
      <MutationOutcomeLine
        outcome={settledOn(
          ["userConfigWrite"],
          [
            {
              sessionId: APPLIED_SESSION,
              bindingId: "leg-applied" as RuntimeBindingId,
              outcome: "applied",
            },
            failedOn(TITLED_SESSION),
            failedOn(UNTITLED_CHAT),
            failedOn(UNTITLED_PROJECT),
            failedOn(UNLISTED_SESSION),
          ],
        )}
        sessionDirectory={DIRECTORY}
        clock={new ManualClock(0)}
      />,
      {
        wrapper: ({ children }) => (
          <ServedProviderSections>
            <LiveAnnouncerProvider announcer={announcer}>{children}</LiveAnnouncerProvider>
          </ServedProviderSections>
        ),
      },
    );
    expect(linesOf(container)).toStrictEqual([
      "Saved to Codex's settings. New sessions use it.",
      "Refresh-token expiry is still running with the old setting",
      "New chat is still running with the old setting",
      "New session is still running with the old setting",
    ]);
    const untitledNames = [...container.querySelectorAll(".meridian-mcp__untitled-session")].map(
      (name) => name.textContent,
    );
    expect(untitledNames).toStrictEqual(["New chat", "New session"]);
    // Read out as drawn, line by line, the names included.
    expect(spoken()).toStrictEqual([
      "Saved to Codex's settings. New sessions use it.",
      "Refresh-token expiry is still running with the old setting",
      "New chat is still running with the old setting",
      "New session is still running with the old setting",
    ]);
    for (const hidden of [TITLED_SESSION, "mcp.server.configWriteConflict", "failed", "applied"]) {
      expect(container.textContent).not.toContain(hidden);
    }
  });

  it("draws and says a failed session's line only once the session list names it", () => {
    const outcome = settledOn(
      ["userConfigWrite"],
      [
        {
          sessionId: UNLISTED_SESSION,
          bindingId: "leg-unlisted" as RuntimeBindingId,
          outcome: "failed",
          errorCode: "mcp.server.configWriteConflict",
        },
      ],
    );
    const drawOver = (sessionDirectory: SessionDirectoryState): React.JSX.Element => (
      <MutationOutcomeLine
        outcome={outcome}
        sessionDirectory={sessionDirectory}
        clock={new ManualClock(0)}
      />
    );
    const { announcer, spoken } = spiedAnnouncer();
    const { container, rerender } = render(drawOver({ status: "reading" }), {
      wrapper: ({ children }) => (
        <ServedProviderSections>
          <LiveAnnouncerProvider announcer={announcer}>{children}</LiveAnnouncerProvider>
        </ServedProviderSections>
      ),
    });
    expect(linesOf(container)).toStrictEqual(["Saved to Codex's settings. New sessions use it."]);
    expect(container.textContent).not.toContain("Loading…");

    rerender(drawOver(DIRECTORY));
    expect(linesOf(container)).toStrictEqual(["Saved to Codex's settings. New sessions use it."]);

    rerender(
      drawOver({
        status: "served",
        chatCount: DIRECTORY.chatCount,
        sessions: [
          ...DIRECTORY.sessions,
          sessionListEntry({ sessionId: UNLISTED_SESSION, name: "Fix login" }),
        ],
      }),
    );
    expect(linesOf(container)).toStrictEqual([
      "Saved to Codex's settings. New sessions use it.",
      "Fix login is still running with the old setting",
    ]);
    // The session's line is said when it is drawn; the grade's line is not said again.
    expect(spoken()).toStrictEqual([
      "Saved to Codex's settings. New sessions use it.",
      "Fix login is still running with the old setting",
    ]);
  });

  it("says a failed session's line once, and nothing more when a lost list is restated", () => {
    const outcome = settledOn(
      ["userConfigWrite"],
      [
        {
          sessionId: TITLED_SESSION,
          bindingId: "leg-titled" as RuntimeBindingId,
          outcome: "failed",
          errorCode: "mcp.server.configWriteConflict",
        },
      ],
    );
    const drawOver = (sessionDirectory: SessionDirectoryState): React.JSX.Element => (
      <MutationOutcomeLine
        outcome={outcome}
        sessionDirectory={sessionDirectory}
        clock={new ManualClock(0)}
      />
    );
    const { announcer, spoken } = spiedAnnouncer();
    const { container, rerender } = render(drawOver(DIRECTORY), {
      wrapper: ({ children }) => (
        <ServedProviderSections>
          <LiveAnnouncerProvider announcer={announcer}>{children}</LiveAnnouncerProvider>
        </ServedProviderSections>
      ),
    });
    const sessionLine = "Refresh-token expiry is still running with the old setting";
    expect(linesOf(container)).toContain(sessionLine);

    // The feed lost its place, then restated the same list: a re-read, not a new outcome.
    rerender(
      drawOver({
        status: "failed",
        refusal: refuse(
          "subscription-reopen",
          "subscription-reopen-failed",
          "Live updates paused · Reconnecting…",
        ),
        retryStanding: "retrying",
      }),
    );
    expect(linesOf(container)).not.toContain(sessionLine);
    rerender(drawOver(DIRECTORY));
    expect(linesOf(container)).toContain(sessionLine);
    expect(spoken()).toStrictEqual([
      "Saved to Codex's settings. New sessions use it.",
      sessionLine,
    ]);
  });
});
