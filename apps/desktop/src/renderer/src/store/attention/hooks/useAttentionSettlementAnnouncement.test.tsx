import { renderHook } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import type { AttentionItem } from "@ai-sidekicks/contracts/attention";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { spiedAnnouncer } from "#test/helpers/spied-announcer.js";
import { AttentionSummary } from "../summary.js";
import { useAttentionSettlementAnnouncement } from "./useAttentionSettlementAnnouncement.js";

/** One approval in the machine-wide projection. */
function item(id: string): AttentionItem {
  return {
    id,
    momentId: `moment-${id}`,
    sessionId: "019b7892-1a00-7c31-8110-cca0117a0a01" as SessionId,
    trigger: "pendingApproval",
    severity: "actionable",
    displayName: "Fix the login flow",
    stateWord: "Waiting on you",
    sourceEventId: `event-for-${id}`,
    createdAt: "2026-01-01T10:00:00.000Z",
    bannerState: "pending",
    seen: false,
  };
}

/** Watch the bell through the same summary and announcer as the active window. */
function listen(items: readonly AttentionItem[]): {
  readonly read: (items: readonly AttentionItem[]) => void;
  readonly spoken: () => readonly string[];
} {
  const { announcer, spoken } = spiedAnnouncer();
  const { rerender } = renderHook(
    (projection: readonly AttentionItem[]) => {
      useAttentionSettlementAnnouncement(new AttentionSummary(projection).waiting.length, true);
    },
    {
      initialProps: items,
      wrapper: ({ children }) => (
        <LiveAnnouncerProvider announcer={announcer}>{children}</LiveAnnouncerProvider>
      ),
    },
  );
  return { read: rerender, spoken };
}

describe("the attention notifier", () => {
  it("announces nothing from the first settled read", () => {
    const { spoken } = listen([item("attention-1"), item("attention-2")]);
    expect(spoken()).toStrictEqual([]);
  });

  it("announces an item that arrives after the baseline, once", () => {
    const first = item("attention-1");
    const arrival = item("attention-2");
    const { read, spoken } = listen([first]);
    read([first, arrival]);
    expect(spoken()).toStrictEqual(["2 items need you."]);
    read([first, arrival]);
    expect(spoken()).toStrictEqual(["2 items need you."]);
  });

  it("stays silent across repeated reads of a large standing projection", () => {
    const standing = Array.from({ length: 201 }, (_unused, index) =>
      item(`standing-${String(index)}`),
    );
    const { read, spoken } = listen(standing);
    read([...standing]);
    expect(spoken()).toStrictEqual([]);
    read([...standing]);
    expect(spoken()).toStrictEqual([]);
  });
});
